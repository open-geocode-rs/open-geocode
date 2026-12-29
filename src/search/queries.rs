use super::*;

pub(super) struct Queries<'a> {
    pub(super) fields: &'a Fields,
    pub(super) context: &'a Arc<ContextPostings>,
    pub(super) reader: &'a IndexReader,
    pub(super) tagger: &'a LatticeTagger,
    pub(super) pack: &'a pack::Reader,
    pub(super) parcel_statistics: &'a ParcelStatistics,
    pub(super) places: bool,
    pub(super) columns: &'a Arc<HashMap<SegmentId, SegmentColumns>>,
    pub(super) blocks: &'a near::Blocks,
    pub(super) near_words: &'a Memo<NearWords, Arc<[String]>>,
    pub(super) marker_words: &'a MarkerWords,
    pub(super) marked_numbers: &'a Memo<String, Arc<[String]>>,
    pub(super) area_words: &'a ReadMemo<RowIndex, Arc<[String]>>,
    pub(super) own_names: &'a ReadMemo<RowIndex, Arc<[String]>>,
    pub(super) postcode_weights: &'a ReadMemo<String, Arc<CountryWeights>>,
    pub(super) token_totals: &'a HashMap<Field, u64>,
    pub(super) place_table: &'a crate::pack::places::Reader,
}

impl<'a> Queries<'a> {
    pub(super) fn term_query(&self, term: Term, option: IndexRecordOption) -> Box<dyn Query> {
        if term.field() == self.fields.context_text {
            return Box::new(context::ContextTermQuery::new(
                Arc::clone(self.context),
                term,
                option.has_freq(),
            ));
        }
        Box::new(TermQuery::new(term, option))
    }

    fn grams_of(&self, field: Field) -> Option<Field> {
        self.fields.grams_of(field)
    }

    pub(super) fn word_prefix_query_in(
        &self,
        term: Term,
        max_expansions: u32,
        expanded_in: Field,
    ) -> Box<dyn Query> {
        let grams = self.grams_of(term.field());
        if term.field() == expanded_in && grams.is_none() {
            return self.word_prefix_query(term, max_expansions);
        }
        Box::new(PhrasePrefix::expanded_in(
            Vec::new(),
            term.clone(),
            max_expansions,
            (term.field() != expanded_in).then_some(expanded_in),
            grams,
        ))
    }

    pub(super) fn word_prefix_query(&self, term: Term, max_expansions: u32) -> Box<dyn Query> {
        if term.field() == self.fields.context_text {
            return Box::new(context::ContextPrefixQuery::new(
                Arc::clone(self.context),
                &term,
                max_expansions,
            ));
        }
        let mut query = PhrasePrefixQuery::new(vec![term]);
        query.set_max_expansions(max_expansions);
        Box::new(query)
    }

    pub(super) fn doc_freq(&self, searcher: &Searcher, term: &Term) -> Result<u64> {
        if term.field() == self.fields.context_text {
            return self.context.doc_freq(term.serialized_value_bytes());
        }
        Ok(searcher.doc_freq(term)?)
    }

    pub(super) fn visit_terms<A: tantivy_fst::Automaton<State: Clone>>(
        &self,
        searcher: &Searcher,
        field: Field,
        automaton: impl Fn() -> A,
        from: &[u8],
        until: Option<&[u8]>,
        visit: &mut dyn FnMut(&[u8], u64) -> Result<bool>,
    ) -> Result<()> {
        if field == self.fields.context_text {
            let context = &self.context;
            return context.visit(automaton(), from, until, &mut |key, value| {
                visit(key, context.doc_freq_of(value)?)
            });
        }
        for segment in searcher.segment_readers() {
            let index = segment.inverted_index(field)?;
            let builder = index.terms().search(automaton()).ge(from);
            let builder = match until {
                Some(until) => builder.lt(until),
                None => builder,
            };
            let mut terms = builder.into_stream()?;
            while terms.advance() {
                if !visit(terms.key(), u64::from(terms.value().doc_freq))? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub(super) fn build_query(
        &self,
        plan: &QueryPlan,
        pass: Pass,
        filters: &Filters<'_>,
        areas: &AreaWords,
    ) -> Result<Box<dyn Query>> {
        let mut clauses = Vec::new();
        if let Some(number) = &plan.house_number {
            clauses.push((
                Occur::Must,
                self.house_number_query(number, plan.unit.as_deref(), pass)?,
            ));
        }
        clauses.extend(self.subject_clauses(plan, pass, areas));
        for word in &plan.optional {
            clauses.push((Occur::Should, self.word_query(word, &plan.spellings)));
        }
        clauses.push(self.product_clause());
        clauses.push(self.parcel_clause());
        clauses.extend(self.scope_clauses(filters));
        Ok(Box::new(BooleanQuery::new(optional_union(clauses))))
    }

    pub(super) fn bounded(&self, query: Box<dyn Query>, boxes: &[BoundingBox]) -> Bounded {
        let bounds = boxes
            .iter()
            .map(|&bbox| quantized_bounds(bbox))
            .collect::<Vec<_>>();
        let ranges = self.blocks.overlapping_any(&bounds);
        Bounded::new(query, bounds, Arc::clone(self.columns), ranges)
    }

    pub(super) fn area_words(&self, record_id: RowIndex) -> Result<Arc<[String]>> {
        self.area_words.get_or(record_id, || {
            let name = self.pack.record_summary(record_id)?.name;
            Ok(names_of(self.pack, record_id, &name)?
                .iter()
                .flat_map(|name| name.split_whitespace().map(str::to_string))
                .collect())
        })
    }

    pub(super) fn own_names(&self, record_id: RowIndex) -> Result<Arc<[String]>> {
        self.own_names.get_or(record_id, || {
            let names = self.pack.records().names(record_id)?;
            Ok(names.iter().filter_map(|name| search_key(name)).collect())
        })
    }

    pub(super) fn bbox_query(&self, bbox: BoundingBox) -> Box<dyn Query> {
        let bounds = quantized_bounds(bbox);
        Box::new(ConstScoreQuery::new(
            Box::new(Extent::new(
                bounds,
                Arc::clone(self.columns),
                self.blocks.overlapping(bounds),
            )),
            0.0,
        ))
    }

    pub(super) fn subject_clauses(
        &self,
        plan: &QueryPlan,
        pass: Pass,
        areas: &AreaWords,
    ) -> Vec<(Occur, Box<dyn Query>)> {
        let mut clauses = Vec::new();
        let spellings = &plan.spellings;
        let as_written = |word: &str| {
            if plan.house_number.is_some() {
                self.street_word_query(word, spellings)
            } else {
                self.word_query(word, spellings)
            }
        };
        let what = |word: &str| -> Box<dyn Query> {
            let forms = plan.full_forms(word);
            if forms.is_empty() {
                return as_written(word);
            }
            Box::new(Union::max(
                std::iter::once(word.to_string())
                    .chain(forms)
                    .map(|form| as_written(&form))
                    .collect(),
            ))
        };
        let anywhere = plan.context.is_empty() || pass == Pass::Lenient;
        let stated = plan
            .context
            .iter()
            .flat_map(|part| &part.words)
            .collect::<HashSet<_>>();
        let mut named = Vec::new();
        let mut all_stand_in = true;
        for word in &plan.subject {
            let stands_in = anywhere && !stated.contains(&word.text);
            let query = if stands_in {
                self.word_or_area_query(what(&word.text), &word.text, spellings, areas)
            } else {
                what(&word.text)
            };
            let occur = if word.required
                || (pass == Pass::Lenient
                    && plan.house_number.is_some()
                    && self.tagger.dictionaries().is_direction(&word.text))
            {
                all_stand_in &= stands_in;
                named.push(word);
                Occur::Must
            } else {
                Occur::Should
            };
            clauses.push((occur, query));
        }
        if all_stand_in && !named.is_empty() {
            let names = named
                .into_iter()
                .map(|word| (Occur::Should, what(&word.text)))
                .collect();
            clauses.push((
                Occur::Must,
                Box::new(ConstScoreQuery::new(
                    Box::new(BooleanQuery::new(names)),
                    0.0,
                )),
            ));
        }
        let unplaced = |words: &mut dyn Iterator<Item = &Word>| {
            words
                .map(|word| {
                    let query =
                        self.word_or_area_query(what(&word.text), &word.text, spellings, areas);
                    (Occur::Should, query)
                })
                .collect::<Vec<_>>()
        };
        if plan.subject.is_empty() {
            let (describing, naming): (Vec<_>, Vec<_>) = plan
                .unplaced
                .iter()
                .partition(|word| self.tagger.dictionaries().describes_street(&word.text));
            let (floored, ranked) = if naming.is_empty() {
                (describing, Vec::new())
            } else {
                (naming, describing)
            };
            let floored = unplaced(&mut floored.into_iter());
            let floor = unplaced_floor(floored.len());
            let at_least: Box<dyn Query> = if floor > 1 && floor < floored.len() {
                Box::new(AtLeast::new(
                    floored.into_iter().map(|(_, query)| query).collect(),
                    floor,
                ))
            } else {
                Box::new(BooleanQuery::with_minimum_required_clauses(floored, floor))
            };
            clauses.push((Occur::Must, at_least));
            clauses.extend(unplaced(&mut ranked.into_iter()));
        } else {
            clauses.extend(unplaced(&mut plan.unplaced.iter()));
        }
        for part in &plan.context {
            let stated = if pass.requires_locality() && part.label == Label::Locality {
                self.stated_names(part, &areas.known)
            } else {
                None
            };
            let clause = match stated {
                Some(stated) => (
                    Occur::Must,
                    match &areas.postal {
                        Some(postcode) => Box::new(BooleanQuery::new(vec![
                            (Occur::Should, self.locality_part_query(&stated)),
                            (
                                Occur::Should,
                                exact_term(self.fields.postcode_exact, postcode),
                            ),
                        ])),
                        None => self.locality_part_query(&stated),
                    },
                ),
                None => (
                    Occur::Should,
                    self.context_part_query(part, spellings, areas),
                ),
            };
            clauses.push(clause);
        }
        clauses
    }

    pub(super) fn word_or_area_query(
        &self,
        what: Box<dyn Query>,
        word: &str,
        spellings: &Spellings,
        areas: &AreaWords,
    ) -> Box<dyn Query> {
        let weight = areas.stand_ins.get(word).copied().unwrap_or_default();
        let as_written = self.term_query(
            Term::from_field_text(self.fields.context_text, word),
            IndexRecordOption::Basic,
        );
        let mut alternatives: Vec<Box<dyn Query>> = vec![
            what,
            Box::new(ConstScoreQuery::new(as_written, weight)),
            Box::new(ConstScoreQuery::new(
                self.area_query(word, spellings, areas),
                0.0,
            )),
        ];
        if let Some(postcode) = self.postcode_query(word, &areas.postcodes) {
            alternatives.push(Box::new(ConstScoreQuery::new(postcode, weight)));
        }
        Box::new(Union::max(alternatives))
    }

    pub(super) fn stand_in_weights(&self, plan: &QueryPlan) -> Result<HashMap<String, Score>> {
        let searcher = self.reader.searcher();
        let field = if plan.house_number.is_some() {
            self.fields.street_text
        } else {
            self.fields.content_text
        };
        let documents = searcher.num_docs() as f64;
        let mut weights = HashMap::new();
        for word in plan.sought_words() {
            if weights.contains_key(word) {
                continue;
            }
            let mut idf = f64::INFINITY;
            for field in [field, self.fields.context_text] {
                let found = self.doc_freq(&searcher, &Term::from_field_text(field, word))? as f64;
                idf = idf.min(tantivy_bm25_idf(documents, found));
            }
            weights.insert(word.clone(), AREA_STANDS_IN_BOOST * idf as Score);
        }
        Ok(weights)
    }

    pub(super) fn locality_part_query(&self, stated: &StatedNames) -> Box<dyn Query> {
        let name = |words: &Vec<String>| -> Box<dyn Query> {
            Box::new(BooleanQuery::new(
                words
                    .iter()
                    .map(|word| (Occur::Must, self.area_term_query(word)))
                    .collect(),
            ))
        };
        let occur = if stated.any {
            Occur::Should
        } else {
            Occur::Must
        };
        Box::new(BooleanQuery::new(
            stated
                .names
                .iter()
                .map(|words| (occur, name(words)))
                .collect(),
        ))
    }

    pub(super) fn place_runs(&self, words: &[String], known: &HashSet<String>) -> Vec<Vec<String>> {
        let dictionaries = self.tagger.dictionaries();
        let is_name = |words: &[String]| {
            words.iter().all(|word| known.contains(word))
                && dictionary_key(&words.join(" ")).is_some_and(|key| {
                    dictionaries.contains(NameField::Locality, &key)
                        || dictionaries.contains(NameField::Region, &key)
                })
        };
        if is_name(words) {
            return vec![words.to_vec()];
        }
        let mut names = Vec::<Vec<String>>::new();
        let mut start = 0;
        while start < words.len() {
            match (start + 1..=words.len())
                .rev()
                .find(|&end| is_name(&words[start..end]))
            {
                Some(end) => {
                    let name = words[start..end].to_vec();
                    if !names.contains(&name) {
                        names.push(name);
                    }
                    start = end;
                }
                None => start += 1,
            }
        }
        names
    }

    pub(super) fn area_rows(&self, text: &str) -> Result<Vec<RowIndex>> {
        let mut rows = Vec::new();
        for id in self.place_table.exact(text) {
            let entry = self.place_table.entry(id)?;
            if entry.kind != crate::pack::places::Kind::Postal
                && let Some(row) = entry.row
            {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    pub(super) fn stated_names(
        &self,
        part: &ContextPart,
        known: &HashSet<String>,
    ) -> Option<StatedNames> {
        let names = self.place_runs(&part.words, known);
        match names.as_slice() {
            [] => return StatedNames::known_words(part, known),
            [whole] if *whole == part.words => return Some(StatedNames::whole(whole.clone())),
            _ => {}
        }
        let table = self.place_table;
        let ids = names
            .iter()
            .map(|name| table.exact(&name.join(" ")))
            .collect::<Vec<_>>();
        let any = ids.iter().enumerate().any(|(index, left)| {
            ids[index + 1..].iter().any(|right| {
                !left.is_empty()
                    && !right.is_empty()
                    && !left.iter().any(|&a| {
                        table.extent(a).is_ok_and(|extent| {
                            right.iter().any(|&b| {
                                a == b
                                    || table.extent(b).is_ok_and(|other| extent.intersects(&other))
                            })
                        })
                    })
            })
        });
        Some(StatedNames { names, any })
    }

    pub(super) fn postal_town(&self, names: &[Vec<String>], postcode: &str) -> Result<bool> {
        let searcher = self.reader.searcher();
        for name in names {
            let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![
                (
                    Occur::Must,
                    exact_term(self.fields.postcode_exact, postcode),
                ),
                (Occur::Must, self.layer_query(Layer::Address.as_str())),
            ];
            clauses.extend(
                name.iter()
                    .map(|word| (Occur::Must, self.area_term_query(word))),
            );
            if !self
                .house_search(
                    &searcher,
                    &BooleanQuery::new(clauses),
                    &TopDocs::with_limit(1),
                )?
                .is_empty()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn places_named(&self, key: &str) -> Result<Vec<RowIndex>> {
        let mut clauses = key
            .split_whitespace()
            .map(|word| {
                (
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.fields.name_text, word),
                        IndexRecordOption::Basic,
                    )) as Box<dyn Query>,
                )
            })
            .collect::<Vec<_>>();
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let layers = [Layer::Locality, Layer::Neighbourhood, Layer::Place]
            .map(|layer| (Occur::Should, self.layer_query(layer.as_str())));
        clauses.push((Occur::Must, Box::new(BooleanQuery::new(layers.into()))));
        let searcher = self.reader.searcher();
        let docs = searcher.search(
            &BooleanQuery::new(clauses),
            &TopDocs::with_limit(MAX_PLACES_NAMED),
        )?;
        let records = self.pack.records();
        let mut places = Vec::new();
        for (_, doc) in docs {
            let (first, count) = document_records(self.columns, &searcher, doc)?;
            for offset in 0..count {
                let record_id = first + offset;
                if records
                    .names(record_id)?
                    .iter()
                    .any(|name| search_key(name).as_deref() == Some(key))
                {
                    places.push(record_id);
                }
            }
        }
        Ok(places)
    }

    pub(super) fn known_area_words<'w>(
        &self,
        words: impl IntoIterator<Item = &'w String>,
    ) -> Result<HashSet<String>> {
        let searcher = self.reader.searcher();
        let mut known = HashSet::new();
        for word in words {
            if !known.contains(word)
                && self.doc_freq(
                    &searcher,
                    &Term::from_field_text(self.fields.context_text, word),
                )? > 0
            {
                known.insert(word.clone());
            }
        }
        Ok(known)
    }

    pub(super) fn context_part_query(
        &self,
        part: &ContextPart,
        spellings: &Spellings,
        areas: &AreaWords,
    ) -> Box<dyn Query> {
        let mut alternatives = part
            .words
            .iter()
            .map(|word| (Occur::Should, self.area_query(word, spellings, areas)))
            .collect::<Vec<_>>();
        if part.words.len() > 1
            && let Some(postcode) = self.postcode_query(&part.words.join(" "), &areas.postcodes)
        {
            alternatives.push((Occur::Should, postcode));
        }
        Box::new(BooleanQuery::new(alternatives))
    }

    pub(super) fn word_query(&self, word: &str, spellings: &Spellings) -> Box<dyn Query> {
        self.fields_query(
            word,
            spellings,
            &[
                (
                    self.fields.name_text,
                    NAME_BOOST,
                    IndexRecordOption::WithFreqs,
                ),
                (self.fields.content_text, 1.0, IndexRecordOption::WithFreqs),
                (
                    self.fields.address_number,
                    NUMBER_BOOST,
                    IndexRecordOption::Basic,
                ),
            ],
        )
    }

    pub(super) fn street_word_query(&self, word: &str, spellings: &Spellings) -> Box<dyn Query> {
        self.spelt_query(
            self.fields.street_text,
            word,
            IndexRecordOption::WithFreqs,
            spellings,
        )
    }

    pub(super) fn area_query(
        &self,
        word: &str,
        spellings: &Spellings,
        areas: &AreaWords,
    ) -> Box<dyn Query> {
        let context = self.spelt_query(
            self.fields.context_text,
            word,
            IndexRecordOption::WithFreqs,
            spellings,
        );
        let mut alternatives = vec![(Occur::Should, context)];
        if let Some(postcode) = self.postcode_query(word, &areas.postcodes) {
            alternatives.push((Occur::Should, postcode));
        }
        Box::new(BooleanQuery::new(alternatives))
    }

    pub(super) fn postcode_query(
        &self,
        term: &str,
        postcodes: &PostcodeWeights,
    ) -> Option<Box<dyn Query>> {
        let weights = postcodes
            .terms
            .get(term)
            .filter(|weights| !weights.is_empty())?;
        let country = |country: CountryCode| exact_term(self.fields.country_code, country.as_str());
        let clauses = weights
            .iter()
            .map(|&(in_country, weight)| {
                let mut parts: Vec<(Occur, Box<dyn Query>)> =
                    vec![(Occur::Must, exact_term(self.fields.postcode_exact, term))];
                match in_country {
                    Some(in_country) => parts.push((Occur::Must, country(in_country))),
                    None => parts.extend(
                        self.pack
                            .postcode_addresses()
                            .countries()
                            .map(|other| (Occur::MustNot, country(other))),
                    ),
                }
                let query: Box<dyn Query> = Box::new(ConstScoreQuery::new(
                    Box::new(BooleanQuery::new(parts)),
                    weight,
                ));
                (Occur::Should, query)
            })
            .collect();
        Some(Box::new(BooleanQuery::new(clauses)))
    }

    pub(super) fn area_term_query(&self, word: &str) -> Box<dyn Query> {
        self.term_query(
            Term::from_field_text(self.fields.context_text, word),
            IndexRecordOption::WithFreqs,
        )
    }

    pub(super) fn fields_query(
        &self,
        word: &str,
        spellings: &Spellings,
        fields: &[(Field, Score, IndexRecordOption)],
    ) -> Box<dyn Query> {
        Box::new(Union::sum(
            fields
                .iter()
                .map(|&(field, boost, option)| {
                    let term = self.spelt_query(field, word, option, spellings);
                    Box::new(BoostQuery::new(term, boost)) as Box<dyn Query>
                })
                .collect(),
        ))
    }

    pub(super) fn spelt_query(
        &self,
        field: Field,
        word: &str,
        option: IndexRecordOption,
        spellings: &Spellings,
    ) -> Box<dyn Query> {
        let term = |text: &str, option| -> Box<dyn Query> {
            self.term_query(Term::from_field_text(field, text), option)
        };
        let Some(spelt) = spellings.words.get(&(field, word.to_string())) else {
            return term(word, option);
        };
        let mut alternatives = vec![term(word, option)];
        if let Some(corrected) = &spelt.corrected {
            alternatives.push(Box::new(BoostQuery::new(
                term(corrected, option),
                CORRECTED_BOOST,
            )));
        }
        if !spelt.near.is_empty() {
            let near = spelt
                .near
                .iter()
                .map(|text| (Occur::Should, term(text, IndexRecordOption::Basic)))
                .collect();
            alternatives.push(Box::new(ConstScoreQuery::new(
                Box::new(BooleanQuery::new(near)),
                0.0,
            )));
        }
        Box::new(Union::max(alternatives))
    }

    pub(super) fn spellings<'p>(
        &self,
        plans: impl Iterator<Item = &'p QueryPlan>,
    ) -> Result<Arc<Spellings>> {
        let searcher = self.reader.searcher();
        let mut spellings = Spellings::default();
        for plan in plans {
            let subject: &[Field] = if plan.house_number.is_some() {
                &[self.fields.street_text, self.fields.context_text]
            } else {
                &[
                    self.fields.name_text,
                    self.fields.content_text,
                    self.fields.context_text,
                ]
            };
            let context_fields = [self.fields.context_text];
            let words = (plan.subject.iter())
                .map(|word| (word.text.as_str(), word.corrected.as_deref(), subject))
                .chain(
                    (plan.unplaced.iter())
                        .map(|word| (word.text.as_str(), word.corrected.as_deref(), subject)),
                )
                .chain(
                    plan.optional
                        .iter()
                        .map(|word| (word.as_str(), None, subject)),
                )
                .chain(
                    plan.context
                        .iter()
                        .filter(|part| !part.is_postcode())
                        .flat_map(|part| &part.words)
                        .map(|word| (word.as_str(), None, &context_fields[..])),
                );
            for (word, correction, fields) in words {
                let variants = numbered_area::respellings(word);
                let edits = allowed_edits(word);
                let correction = correction.filter(|text| typo_distance(word, text).is_some());
                for &field in fields {
                    let std::collections::hash_map::Entry::Vacant(slot) =
                        spellings.words.entry((field, word.to_owned()))
                    else {
                        continue;
                    };
                    let respelt = variants
                        .iter()
                        .filter(|text| {
                            self.doc_freq(&searcher, &Term::from_field_text(field, text))
                                .is_ok_and(|documents| documents > 0)
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    let spelt = if respelt.is_empty() {
                        let Some(most) = edits else {
                            continue;
                        };
                        let near = self.near_terms(
                            &searcher,
                            field,
                            word,
                            Edits::Whole(most),
                            correction,
                        )?;
                        if near.is_empty() && correction.is_none() {
                            continue;
                        }
                        Spelt {
                            corrected: correction.map(str::to_owned),
                            near,
                        }
                    } else {
                        Spelt {
                            corrected: None,
                            near: respelt,
                        }
                    };
                    slot.insert(spelt);
                }
            }
        }
        Ok(Arc::new(spellings))
    }

    pub(super) fn near_terms(
        &self,
        searcher: &Searcher,
        field: Field,
        word: &str,
        edits: Edits,
        corrected: Option<&str>,
    ) -> Result<Vec<String>> {
        let key = (field, Box::from(word), corrected.map(Box::from), edits);
        let found = self.near_words.get_or(key, || {
            self.walk_near_terms(searcher, field, word, edits, corrected)
        })?;
        Ok(found.to_vec())
    }

    fn walk_near_terms(
        &self,
        searcher: &Searcher,
        field: Field,
        word: &str,
        edits: Edits,
        corrected: Option<&str>,
    ) -> Result<Arc<[String]>> {
        let shared = match edits {
            Edits::Whole(most) if allowed_edits(word) == Some(most) => typo_automaton(word),
            _ => None,
        };
        let dfa = shared.unwrap_or_else(|| {
            Rc::new(match edits {
                Edits::Whole(most) => automaton_builder(most).build_dfa(word),
                Edits::Prefix(most) => automaton_builder(most).build_prefix_dfa(word),
            })
        });
        let dfa = dfa.as_ref();
        let prefix = first_chars(word);
        let written = self.doc_freq(searcher, &Term::from_field_text(field, word))?;
        let upper = utf8_prefix_end(prefix);
        let mut found = HashMap::<Vec<u8>, (u8, u64)>::new();
        self.visit_terms(
            searcher,
            field,
            || Levenshtein(dfa),
            prefix.as_bytes(),
            Some(&upper),
            &mut |term, documents| {
                if term == word.as_bytes() || Some(term) == corrected.map(str::as_bytes) {
                    return Ok(true);
                }
                let Distance::Exact(distance) = dfa.eval(term) else {
                    return Ok(true);
                };
                found.entry(term.to_vec()).or_insert((distance, 0)).1 += documents;
                Ok(true)
            },
        )?;
        let mut found = found
            .into_iter()
            .filter(|(_, (_, docs))| *docs > written)
            .collect::<Vec<_>>();
        found.sort_unstable_by(
            |(left, (left_edits, left_docs)), (right, (right_edits, right_docs))| {
                (left_edits, std::cmp::Reverse(left_docs), left).cmp(&(
                    right_edits,
                    std::cmp::Reverse(right_docs),
                    right,
                ))
            },
        );
        Ok(found
            .into_iter()
            .take(MAX_TYPO_TERMS)
            .filter_map(|(term, _)| String::from_utf8(term).ok())
            .collect())
    }

    pub(super) fn with_number_forms(&self, mut plan: QueryPlan) -> Result<QueryPlan> {
        let Some(number) = plan.house_number.as_mut() else {
            return Ok(plan);
        };
        if number.plain().is_some() {
            return Ok(plan);
        }
        let sought = number_runs(&number.text);
        let base = number.base.to_string();
        let mut starts = Vec::with_capacity(2);
        if let Some(next) = sought.get(1) {
            let first = next.chars().next().unwrap_or_default();
            if first.is_ascii_digit() {
                starts.push(format!("{base} {next}"));
            } else {
                starts.push(format!("{base} {first}"));
                if first > ':' {
                    starts.push(format!("{base}{first}"));
                }
            }
        }
        let mut forms = NumberForms::of(&number.text);
        let searcher = self.reader.searcher();
        for segment in searcher.segment_readers() {
            let index = segment.inverted_index(self.fields.address_number)?;
            for start in &starts {
                let end = utf8_prefix_end(start);
                let mut terms = index.terms().range().ge(start).lt(&end).into_stream()?;
                while terms.advance() {
                    let Ok(term) = std::str::from_utf8(terms.key()) else {
                        continue;
                    };
                    let held = match number_fit(&sought, &number_runs(term)) {
                        Some(NumberFit::Stated) => &mut forms.stated,
                        Some(NumberFit::Abbreviated) => &mut forms.abbreviated,
                        None => continue,
                    };
                    if !held.iter().any(|form| form == term) {
                        held.push(term.to_string());
                    }
                }
            }
        }
        number.forms = forms;
        Ok(plan)
    }

    pub(super) fn house_number_query(
        &self,
        number: &HouseNumber,
        unit: Option<&str>,
        pass: Pass,
    ) -> Result<Box<dyn Query>> {
        let term = |text: &str| exact_term(self.fields.address_number, text);
        let mut stated = number
            .forms
            .terms()
            .map(|spelling| {
                Box::new(BoostQuery::new(term(spelling), NUMBER_BOOST)) as Box<dyn Query>
            })
            .collect::<Vec<_>>();
        if let Some(unit) = unit {
            let searcher = self.reader.searcher();
            let documents = tantivy::query::Bm25StatisticsProvider::total_num_docs(
                &self.house_statistics(&searcher),
            )? as f32;
            let found = searcher.doc_freq(&Term::from_field_text(
                self.fields.address_number,
                &number.text,
            ))? as f32;
            let idf = tantivy_bm25_idf(documents, found);
            stated.push(Box::new(ConstScoreQuery::new(
                term(&number.flat_text(unit)),
                NUMBER_BOOST * idf,
            )));
        }
        let mut alternatives: Vec<(Occur, Box<dyn Query>)> = vec![(
            Occur::Should,
            Box::new(Union::max(stated)) as Box<dyn Query>,
        )];
        if let Some(number) = number.plain() {
            let bound = |field| Bound::Included(Term::from_field_u64(field, number.into()));
            let in_range = BooleanQuery::intersection(vec![
                Box::new(RangeQuery::new(
                    Bound::Unbounded,
                    bound(self.fields.interpolation_start),
                )),
                Box::new(RangeQuery::new(
                    bound(self.fields.interpolation_end),
                    Bound::Unbounded,
                )),
            ]);
            alternatives.push((
                Occur::Should,
                Box::new(ConstScoreQuery::new(Box::new(in_range), RANGE_SCORE)),
            ));
        }
        if pass.street_stands_in() {
            alternatives.push((
                Occur::Should,
                Box::new(ConstScoreQuery::new(
                    self.layer_query(Layer::Street.as_str()),
                    0.0,
                )),
            ));
        }
        Ok(Box::new(BooleanQuery::new(alternatives)))
    }

    pub(super) fn product_clause(&self) -> (Occur, Box<dyn Query>) {
        let occur = if self.places {
            Occur::Must
        } else {
            Occur::MustNot
        };
        (occur, self.layer_query(Layer::Poi.as_str()))
    }

    pub(super) fn house_search<C: tantivy::collector::Collector>(
        &self,
        searcher: &Searcher,
        query: &dyn Query,
        collector: &C,
    ) -> tantivy::Result<C::Fruit> {
        searcher.search_with_statistics_provider(query, collector, &self.house_statistics(searcher))
    }

    pub(super) fn house_statistics<'s>(&self, searcher: &'s Searcher) -> HouseStatistics<'s>
    where
        'a: 's,
    {
        HouseStatistics {
            searcher,
            token_totals: self.token_totals,
            parcels: self.parcel_statistics,
            layer: self.fields.layer,
            country: self.fields.country_code,
            subjects: [
                self.fields.famed_subject_text,
                self.fields.street_subject_text,
            ],
            subject: self.fields.autocomplete_subject_text,
        }
    }

    pub(super) fn parcel_clause(&self) -> (Occur, Box<dyn Query>) {
        (Occur::MustNot, self.layer_query(PARCEL_LAYER))
    }

    pub(super) fn layer_query(&self, layer: &str) -> Box<dyn Query> {
        exact_term(self.fields.layer, layer)
    }

    pub(super) fn countries_query(&self, countries: &[String]) -> Option<Box<dyn Query>> {
        let clauses: Vec<(Occur, Box<dyn Query>)> = countries
            .iter()
            .map(|country| country.trim().to_ascii_uppercase())
            .filter(|country| !country.is_empty())
            .map(|country| {
                (
                    Occur::Should,
                    exact_term(self.fields.country_code, &country),
                )
            })
            .collect();
        (!clauses.is_empty()).then(|| {
            Box::new(ConstScoreQuery::new(
                Box::new(BooleanQuery::new(clauses)),
                0.0,
            )) as Box<dyn Query>
        })
    }

    pub(super) fn scope_clauses(
        &self,
        filters: &Filters<'_>,
    ) -> impl Iterator<Item = (Occur, Box<dyn Query>)> + use<> {
        let layer = filters
            .named_layer()
            .map(|layer| (Occur::Must, self.layer_query(layer)));
        let countries = self
            .countries_query(filters.countries)
            .map(|query| (Occur::Must, query));
        let bbox = filters
            .bbox
            .map(|bbox| (Occur::Must, self.bbox_query(bbox)));
        layer.into_iter().chain(countries).chain(bbox)
    }

    pub(super) fn autocomplete_query(
        &self,
        completion: Completion,
        number: Option<&str>,
        words: &[String],
        typing: bool,
        filters: &Filters<'_>,
    ) -> Result<Option<Box<dyn Query>>> {
        self.autocomplete_query_in(
            completion,
            number,
            words,
            typing,
            filters,
            self.fields.autocomplete_subject_text,
        )
    }

    pub(super) fn autocomplete_query_in(
        &self,
        completion: Completion,
        number: Option<&str>,
        words: &[String],
        typing: bool,
        filters: &Filters<'_>,
        matched: Field,
    ) -> Result<Option<Box<dyn Query>>> {
        let subject = self.fields.autocomplete_subject_text;
        let queried = |field: Field| if field == subject { matched } else { field };
        let last = words.len() - 1;
        let mut near = HashMap::<(Field, usize), Vec<String>>::new();
        if completion == Completion::Typos {
            let searcher = self.reader.searcher();
            for field in [subject, self.fields.context_text] {
                for (at, typed) in words.iter().enumerate() {
                    let Some(most) = allowed_edits(typed) else {
                        continue;
                    };
                    let mut terms =
                        self.near_terms(&searcher, field, typed, Edits::Whole(most), None)?;
                    if terms.len() > 1
                        && let Some(dfa) = typo_automaton(typed)
                    {
                        keep_fewest_edits(&mut terms, &dfa);
                    }
                    if terms.is_empty() && at == last && typing {
                        terms =
                            self.near_terms(&searcher, field, typed, Edits::Prefix(most), None)?;
                        if terms.len() > 1 {
                            let dfa = automaton_builder(most).build_prefix_dfa(typed);
                            keep_fewest_edits(&mut terms, &dfa);
                        }
                    }
                    if !terms.is_empty() {
                        near.insert((field, at), terms);
                    }
                }
            }
            if near.is_empty() {
                return Ok(None);
            }
        }
        let word = |field, at: usize| -> Box<dyn Query> {
            let typed = if at != last || !typing {
                Typed::Whole
            } else {
                Typed::Prefix
            };
            let query = self.autocomplete_word_query(queried(field), &words[at], typed, field);
            let Some(terms) = near.get(&(field, at)) else {
                return query;
            };
            let either = std::iter::once(query)
                .chain(terms.iter().map(|term| {
                    self.term_query(
                        Term::from_field_text(queried(field), term),
                        IndexRecordOption::Basic,
                    )
                }))
                .collect();
            Box::new(Union::sum(either))
        };
        let mut clauses = Vec::new();
        match completion {
            Completion::InOrder if !typing => {
                let terms = words
                    .iter()
                    .map(|word| Term::from_field_text(matched, word))
                    .collect::<Vec<_>>();
                clauses.push((Occur::Must, whole_phrase(terms)));
            }
            Completion::InOrder => {
                clauses.push((
                    Occur::Must,
                    autocomplete_subject_query(
                        matched,
                        words,
                        (matched != subject).then_some(subject),
                        self.grams_of(matched),
                    ),
                ));
            }
            Completion::AddressPrefix => {
                for (at, token) in words.iter().enumerate() {
                    let typed = if at == last
                        || (token.len() >= 4 && !self.tagger.dictionaries().describes_street(token))
                    {
                        Typed::Prefix
                    } else {
                        Typed::Whole
                    };
                    let term = self.autocomplete_word_query(matched, token, typed, subject);
                    let alternate = words
                        .get(at + 1)
                        .filter(|next| is_street_type(next))
                        .and_then(|_| street_ordinal_number(token));
                    let term = match alternate {
                        Some(number) => Box::new(BooleanQuery::new(vec![
                            (Occur::Should, term),
                            (
                                Occur::Should,
                                self.autocomplete_word_query(
                                    matched,
                                    number,
                                    Typed::Whole,
                                    subject,
                                ),
                            ),
                        ])),
                        None => term,
                    };
                    clauses.push((Occur::Must, term));
                }
            }
            Completion::AllWords | Completion::Typos => {
                let optional = |at: usize| {
                    unlisted_contraction(&words[at])
                        && words.iter().any(|other| !unlisted_contraction(other))
                };
                let of_subject = (0..words.len()).map(|at| word(subject, at)).collect();
                clauses.push((Occur::Must, Box::new(Union::sum(of_subject))));
                for at in 0..words.len() {
                    let either: Box<dyn Query> = Box::new(Union::sum(vec![
                        word(subject, at),
                        word(self.fields.context_text, at),
                    ]));
                    let occur = if optional(at) {
                        Occur::Should
                    } else {
                        Occur::Must
                    };
                    clauses.push((occur, either));
                }
            }
        }
        if let Some(number) = number {
            clauses.push((Occur::Must, exact_term(self.fields.address_number, number)));
        }
        clauses.extend(self.scope_clauses(&Filters {
            bbox: None,
            ..*filters
        }));
        clauses.push(self.product_clause());
        clauses.push(self.parcel_clause());
        let query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
        Ok(Some(match filters.bbox {
            Some(bbox) => Box::new(self.bounded(query, &[bbox])),
            None => query,
        }))
    }

    pub(super) fn autocomplete_word_query(
        &self,
        field: Field,
        word: &str,
        typed: Typed,
        expanded_in: Field,
    ) -> Box<dyn Query> {
        let mut alternatives = std::iter::once(word.to_string())
            .chain(lattice::other_forms(word))
            .map(|form| {
                self.term_query(
                    Term::from_field_text(field, &form),
                    IndexRecordOption::WithFreqs,
                )
            })
            .collect::<Vec<_>>();
        match typed {
            Typed::Whole => {}
            Typed::Prefix => alternatives.push(self.word_prefix_query_in(
                Term::from_field_text(field, word),
                AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS,
                expanded_in,
            )),
        }
        Box::new(Union::sum(alternatives))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_corpus::*;

    fn extent_index() -> (
        Searcher,
        Field,
        Arc<HashMap<SegmentId, SegmentColumns>>,
        near::Blocks,
    ) {
        use tantivy::schema::{FAST, STRING, TEXT};

        let mut schema = tantivy::schema::Schema::builder();
        let text = schema.add_text_field("text", TEXT);
        let counts = [
            "record_id",
            RECORD_COUNT_FIELD,
            HOUSE_NUMBER_FIELD,
            INTERPOLATION_START_FIELD,
            INTERPOLATION_END_FIELD,
            NAME_WORDS_FIELD,
            PLACE_RANK_FIELD,
            PROMINENCE_FIELD,
        ]
        .map(|name| schema.add_u64_field(name, FAST));
        for name in [RANK_POSTCODE_FIELD, AREA_POSTCODE_FIELD, COUNTRY_CODE_FIELD] {
            schema.add_text_field(name, STRING | FAST);
        }
        let extent = [MIN_LON_FIELD, MIN_LAT_FIELD, MAX_LON_FIELD, MAX_LAT_FIELD]
            .map(|name| schema.add_i64_field(name, FAST));
        let index = tantivy::Index::create_in_ram(schema.build());
        let mut writer: tantivy::IndexWriter = index
            .writer_with_num_threads(1, 15_000_000)
            .expect("writer");
        for at in 0..5_000i64 {
            let mut document = tantivy::TantivyDocument::default();
            document.add_text(text, if at % 3 == 0 { "a b" } else { "a" });
            for field in counts {
                document.add_u64(field, 0);
            }
            if at % 13 != 0 {
                let lon = (at / 1_024) * 10_000 + (at * 37) % 500;
                let lat = (at * 11) % 900;
                let [min_lon, min_lat, max_lon, max_lat] = extent;
                document.add_i64(min_lon, lon);
                document.add_i64(min_lat, lat);
                document.add_i64(max_lon, lon + (at % 7) * 20);
                document.add_i64(max_lat, lat + (at % 5) * 30);
            }
            writer.add_document(document).expect("add");
        }
        writer.commit().expect("commit");
        let searcher = index.reader().expect("reader").searcher();
        let mut columns = HashMap::new();
        let mut blocks = near::Blocks::default();
        for segment in searcher.segment_readers() {
            let held = SegmentColumns::read(segment).expect("columns");
            let extent = &held.extent;
            blocks.add(
                segment.segment_id(),
                segment.max_doc(),
                [
                    &extent.min_lon,
                    &extent.min_lat,
                    &extent.max_lon,
                    &extent.max_lat,
                ],
            );
            columns.insert(segment.segment_id(), held);
        }
        (searcher, text, Arc::new(columns), blocks)
    }

    const EXTENT_BOXES: [[i64; 4]; 5] = [
        [900_000, 0, 990_000, 900],
        [20_000, 100, 20_300, 400],
        [30_000, 0, 30_100, 1_000],
        [-1, -1, 50_000, 2_000],
        [9_990, 850, 10_010, 870],
    ];

    #[test]
    fn a_bounded_query_skips_blocks_and_keeps_every_match_overlapping_any_box() {
        let (searcher, text, columns, blocks) = extent_index();
        let sets = EXTENT_BOXES
            .iter()
            .map(|&bounds| vec![bounds])
            .chain(EXTENT_BOXES.windows(2).map(<[_]>::to_vec))
            .collect::<Vec<_>>();
        for word in ["a", "b"] {
            let inner = union::tests::term(text, word);
            let every = union::tests::scored(&searcher, inner.as_ref());
            for boxes in &sets {
                let expected = every
                    .iter()
                    .filter(|(address, _)| {
                        let held = &columns
                            [&searcher.segment_reader(address.segment_ord).segment_id()]
                            .extent;
                        let doc = address.doc_id;
                        boxes.iter().any(|&[low_lon, low_lat, high_lon, high_lat]| {
                            held.min_lon
                                .first(doc)
                                .is_some_and(|value| value <= high_lon)
                                && held
                                    .max_lon
                                    .first(doc)
                                    .is_some_and(|value| value >= low_lon)
                                && held
                                    .min_lat
                                    .first(doc)
                                    .is_some_and(|value| value <= high_lat)
                                && held
                                    .max_lat
                                    .first(doc)
                                    .is_some_and(|value| value >= low_lat)
                        })
                    })
                    .copied()
                    .collect::<Vec<_>>();
                let bounded = Bounded::new(
                    inner.box_clone(),
                    boxes.clone(),
                    Arc::clone(&columns),
                    blocks.overlapping_any(boxes),
                );
                assert_eq!(
                    union::tests::scored(&searcher, &bounded),
                    expected,
                    "{word} {boxes:?}"
                );
            }
        }
    }

    #[test]
    fn an_extent_query_matches_what_the_four_range_clauses_matched() {
        let (searcher, text, columns, blocks) = extent_index();
        let range = |name: &str, lower: Bound<i64>, upper: Bound<i64>| -> Box<dyn Query> {
            let field = searcher.schema().get_field(name).expect("field");
            Box::new(RangeQuery::new(
                lower.map(|value| Term::from_field_i64(field, value)),
                upper.map(|value| Term::from_field_i64(field, value)),
            ))
        };
        for bounds in EXTENT_BOXES {
            let [low_lon, low_lat, high_lon, high_lat] = bounds;
            let ranges = ConstScoreQuery::new(
                Box::new(BooleanQuery::intersection(vec![
                    range(MIN_LON_FIELD, Bound::Unbounded, Bound::Included(high_lon)),
                    range(MAX_LON_FIELD, Bound::Included(low_lon), Bound::Unbounded),
                    range(MIN_LAT_FIELD, Bound::Unbounded, Bound::Included(high_lat)),
                    range(MAX_LAT_FIELD, Bound::Included(low_lat), Bound::Unbounded),
                ])),
                0.0,
            );
            let extent = ConstScoreQuery::new(
                Box::new(Extent::new(
                    bounds,
                    Arc::clone(&columns),
                    blocks.overlapping(bounds),
                )),
                0.0,
            );
            let expected = union::tests::scored(&searcher, &ranges);
            assert_eq!(
                union::tests::scored(&searcher, &extent),
                expected,
                "{bounds:?}"
            );
            let narrowed = |query: Box<dyn Query>| {
                BooleanQuery::new(vec![
                    (Occur::Must, union::tests::term(text, "b")),
                    (Occur::Must, query),
                ])
            };
            assert_eq!(
                union::tests::scored(&searcher, &narrowed(Box::new(extent))),
                union::tests::scored(&searcher, &narrowed(Box::new(ranges))),
                "{bounds:?} with a word"
            );
        }
    }

    #[test]
    fn spelling_walks_are_held_apart_by_their_automaton() {
        let searcher = TextSearcher::open(&*RANKING).expect("searcher");
        let queries = searcher.queries();
        let held = searcher.reader.searcher();
        let field = searcher.fields.content_text;
        let walk = |word: &str, edits| -> Vec<String> {
            queries
                .walk_near_terms(&held, field, word, edits, None)
                .expect("walk")
                .to_vec()
        };
        let near = |word: &str, edits| {
            queries
                .near_terms(&held, field, word, edits, None)
                .expect("near")
        };
        for _ in 0..2 {
            for (word, edits) in [
                ("richm", Edits::Whole(1)),
                ("richm", Edits::Prefix(1)),
                ("richmonx", Edits::Whole(1)),
            ] {
                assert_eq!(near(word, edits), walk(word, edits), "{word} {edits:?}");
            }
        }
        assert_eq!(near("richm", Edits::Prefix(1)), ["richmond"]);
        assert!(near("richm", Edits::Whole(1)).is_empty());
    }

    #[test]
    fn held_area_words_are_the_names_read_again() {
        let searcher = TextSearcher::open(&*PLACES).expect("searcher");
        let places = searcher.places();
        for query in ["Roma", "Rome", "Lagos"] {
            for hit in places
                .search(&TextSearchOptions {
                    query: query.to_string(),
                    limit: 5,
                    layer: None,
                    countries: Vec::new(),
                    focus: None,
                    bbox: None,
                })
                .expect("search")
            {
                let id = hit.record_id;
                let name = searcher.pack.record_summary(id).expect("summary").name;
                let read = names_of(&searcher.pack, id, &name)
                    .expect("names")
                    .iter()
                    .flat_map(|name| name.split_whitespace().map(str::to_string))
                    .collect::<Vec<_>>();
                assert!(!read.is_empty(), "{query}");
                for _ in 0..2 {
                    assert_eq!(
                        places.queries().area_words(id).expect("held").to_vec(),
                        read
                    );
                    assert_eq!(
                        searcher.queries().area_words(id).expect("held").to_vec(),
                        read
                    );
                }
            }
        }
    }

    #[test]
    fn a_long_word_with_its_second_and_third_letters_swapped_is_one_typo() {
        let searcher = TextSearcher::open(&*NUMBERS).expect("searcher");

        assert_eq!(typo_distance("mcihael", "michael"), Some(1));
        assert_eq!(
            top_ids(&searcher, "53 Mcihael Jones Drive")[0],
            "osm:node:301"
        );
    }

    #[test]
    fn tantivy_bm25_idf_is_tantivys_own_idf() {
        for (found, documents) in [
            (0_u64, 1_u64),
            (1, 1),
            (3, 10),
            (7, 1_000),
            (12_345, 9_000_000),
        ] {
            let explained = serde_json::to_value(
                tantivy::query::Bm25Weight::for_one_term(found, documents, 1.0).explain(0, 1),
            )
            .expect("explanation");
            let tantivys = explained["details"]
                .as_array()
                .expect("details")
                .iter()
                .find(|detail| {
                    detail["description"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("idf"))
                })
                .and_then(|detail| detail["value"].as_f64())
                .expect("idf") as f32;
            assert_eq!(
                tantivy_bm25_idf(documents as f32, found as f32).to_bits(),
                tantivys.to_bits(),
                "{found} of {documents}"
            );
        }
    }

    #[test]
    fn a_prefix_end_sorts_after_every_extension_of_it() {
        let end = utf8_prefix_end("rue");
        for extended in ["rue", "rue ", "rue9", "ruez", "rue\u{10FFFF}\u{10FFFF}"] {
            assert!(extended.as_bytes() < end.as_slice(), "{extended:?}");
        }
        assert!(b"ruf".as_slice() > end.as_slice());
    }
}
