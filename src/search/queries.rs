use super::*;

pub(super) struct Queries<'a> {
    pub(super) fields: &'a Fields,
    pub(super) context: &'a Arc<ContextPostings>,
    pub(super) reader: &'a IndexReader,
    pub(super) tagger: &'a LatticeTagger,
    pub(super) pack: &'a pack::Reader,
    pub(super) parcel_statistics: &'a ParcelStatistics,
    pub(super) places: bool,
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
        Ok(Box::new(BooleanQuery::new(clauses)))
    }

    pub(super) fn bbox_query(&self, bbox: BoundingBox) -> Box<dyn Query> {
        let degrees = |value: f64| i64::from(quantize(value).unwrap_or(0));
        let range = |field, lower: Bound<i64>, upper: Bound<i64>| -> Box<dyn Query> {
            Box::new(RangeQuery::new(
                lower.map(|value| Term::from_field_i64(field, value)),
                upper.map(|value| Term::from_field_i64(field, value)),
            ))
        };
        let fields = &self.fields;
        Box::new(ConstScoreQuery::new(
            Box::new(BooleanQuery::intersection(vec![
                range(
                    fields.min_lon,
                    Bound::Unbounded,
                    Bound::Included(degrees(bbox.max_lon)),
                ),
                range(
                    fields.max_lon,
                    Bound::Included(degrees(bbox.min_lon)),
                    Bound::Unbounded,
                ),
                range(
                    fields.min_lat,
                    Bound::Unbounded,
                    Bound::Included(degrees(bbox.max_lat)),
                ),
                range(
                    fields.max_lat,
                    Bound::Included(degrees(bbox.min_lat)),
                    Bound::Unbounded,
                ),
            ])),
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
            Box::new(DisjunctionMaxQuery::new(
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
            let occur = if word.required {
                all_stand_in &= stands_in;
                named.push((Occur::Should, what(&word.text)));
                Occur::Must
            } else {
                Occur::Should
            };
            clauses.push((occur, query));
        }
        if all_stand_in && !named.is_empty() {
            clauses.push((
                Occur::Must,
                Box::new(ConstScoreQuery::new(
                    Box::new(BooleanQuery::new(named)),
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
            clauses.push((
                Occur::Must,
                Box::new(BooleanQuery::with_minimum_required_clauses(floored, floor)),
            ));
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
                Some(stated) => (Occur::Must, self.locality_part_query(&stated)),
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
        Box::new(DisjunctionMaxQuery::new(alternatives))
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

    pub(super) fn stated_names(
        &self,
        part: &ContextPart,
        known: &HashSet<String>,
    ) -> Option<StatedNames> {
        let words = &part.words;
        let dictionaries = self.tagger.dictionaries();
        let key = |words: &[String]| dictionary_key(&words.join(" "));
        let names_place = |key: &str| {
            dictionaries.contains(NameField::Locality, key)
                || dictionaries.contains(NameField::Region, key)
        };
        let known_words = |words: &[String]| words.iter().all(|word| known.contains(word));
        let is_name = |words: &[String]| {
            known_words(words) && key(words).is_some_and(|key| names_place(&key))
        };
        if is_name(words) {
            return Some(StatedNames::whole(words.clone()));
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
        if names.is_empty() {
            return StatedNames::known_words(part, known);
        }
        let ids = names
            .iter()
            .map(|name| {
                key(name)
                    .map(|key| dictionaries.areas(&key))
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        let any = ids.iter().enumerate().any(|(index, left)| {
            ids[index + 1..].iter().any(|right| {
                !left.is_empty() && !right.is_empty() && !dictionaries.nest(left, right)
            })
        });
        Some(StatedNames {
            names,
            any,
            whole: false,
        })
    }

    pub(super) fn stated_area(
        &self,
        part: &ContextPart,
        known: &HashSet<String>,
        postcode: Option<&str>,
    ) -> Result<Option<StatedArea>> {
        let names = match part.label {
            Label::Locality => self.stated_names(part, known),
            _ => StatedNames::known_words(part, known),
        };
        let Some(names) = names else {
            return Ok(None);
        };
        let postal = match (part.label, postcode) {
            (Label::Locality, Some(postcode)) => self.postal_town(&names, postcode)?,
            _ => false,
        };
        Ok(Some(StatedArea {
            label: part.label,
            names,
            postal,
        }))
    }

    pub(super) fn postal_town(&self, names: &StatedNames, postcode: &str) -> Result<bool> {
        let searcher = self.reader.searcher();
        for name in &names.names {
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
        Box::new(BooleanQuery::new(
            fields
                .iter()
                .map(|&(field, boost, option)| {
                    let term = self.spelt_query(field, word, option, spellings);
                    (
                        Occur::Should,
                        Box::new(BoostQuery::new(term, boost)) as Box<dyn Query>,
                    )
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
        Box::new(DisjunctionMaxQuery::new(alternatives))
    }

    pub(super) fn spellings<'p>(
        &self,
        plans: impl Iterator<Item = &'p QueryPlan>,
    ) -> Result<Arc<Spellings>> {
        let searcher = self.reader.searcher();
        let mut spellings = Spellings::default();
        for plan in plans {
            let subject_fields = if plan.house_number.is_some() {
                vec![self.fields.street_text, self.fields.context_text]
            } else {
                vec![
                    self.fields.name_text,
                    self.fields.content_text,
                    self.fields.context_text,
                ]
            };
            let context_fields = [self.fields.context_text];
            let subject = &subject_fields[..];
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
                for &field in fields {
                    let respelt = numbered_area::respellings(word)
                        .into_iter()
                        .filter(|text| {
                            self.doc_freq(&searcher, &Term::from_field_text(field, text))
                                .is_ok_and(|documents| documents > 0)
                        })
                        .collect::<Vec<_>>();
                    if !respelt.is_empty() {
                        spellings.words.insert(
                            (field, word.to_string()),
                            Spelt {
                                corrected: None,
                                near: respelt,
                            },
                        );
                    }
                }
                let Some(most) = allowed_edits(word) else {
                    continue;
                };
                let dfa = automaton_builder(most).build_dfa(word);
                let first = first_chars(word);
                let correction = correction
                    .filter(|correction| {
                        correction.starts_with(first)
                            && matches!(dfa.eval(correction), Distance::Exact(_))
                    })
                    .map(str::to_string);
                for &field in fields {
                    if spellings.words.contains_key(&(field, word.to_string())) {
                        continue;
                    }
                    let near = self.near_terms(
                        &searcher,
                        field,
                        word,
                        &dfa,
                        first,
                        correction.as_deref(),
                    )?;
                    if near.is_empty() && correction.is_none() {
                        continue;
                    }
                    spellings.words.insert(
                        (field, word.to_string()),
                        Spelt {
                            corrected: correction.clone(),
                            near,
                        },
                    );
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
        dfa: &DFA,
        prefix: &str,
        corrected: Option<&str>,
    ) -> Result<Vec<String>> {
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
        let letters_end = utf8_prefix_end(&base);
        let ranges = [
            (
                format!("{base} ").into_bytes(),
                format!("{base}!").into_bytes(),
            ),
            (format!("{base}:").into_bytes(), letters_end),
        ];
        let mut forms = NumberForms::of(&number.text);
        let searcher = self.reader.searcher();
        for segment in searcher.segment_readers() {
            let index = segment.inverted_index(self.fields.address_number)?;
            for (from, to) in &ranges {
                let mut terms = index.terms().range().ge(from).lt(to).into_stream()?;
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
            Box::new(DisjunctionMaxQuery::new(stated)) as Box<dyn Query>,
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
            parcels: self.parcel_statistics,
            layer: self.fields.layer,
            country: self.fields.country_code,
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
        let subject = self.fields.autocomplete_subject_text;
        let last = words.len() - 1;
        let lists = match completion {
            Completion::InOrder => None,
            _ if !typing => None,
            _ => self
                .common_completions(subject, &words[last])?
                .zip(self.common_completions(self.fields.context_text, &words[last])?),
        };
        let completes = lists.is_some();
        let (subject_completions, context_completions) = lists.unwrap_or_default();
        let mut near = HashMap::<(Field, usize), Vec<String>>::new();
        if completion == Completion::Typos {
            let searcher = self.reader.searcher();
            for field in [subject, self.fields.context_text] {
                for (at, typed) in words.iter().enumerate() {
                    let Some(most) = allowed_edits(typed) else {
                        continue;
                    };
                    let builder = automaton_builder(most);
                    let first = first_chars(typed);
                    let dfa = builder.build_dfa(typed);
                    let mut terms = self.near_terms(&searcher, field, typed, &dfa, first, None)?;
                    keep_fewest_edits(&mut terms, &dfa);
                    if terms.is_empty() && at == last && typing {
                        let dfa = builder.build_prefix_dfa(typed);
                        terms = self.near_terms(&searcher, field, typed, &dfa, first, None)?;
                        keep_fewest_edits(&mut terms, &dfa);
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
            let completions = if field == subject {
                &subject_completions.0
            } else {
                &context_completions.0
            };
            let typed = if at != last || !typing {
                Typed::Whole
            } else if completes {
                Typed::Completions(completions)
            } else {
                Typed::Prefix
            };
            let query = self.autocomplete_word_query(field, &words[at], typed);
            let Some(terms) = near.get(&(field, at)) else {
                return query;
            };
            let either = std::iter::once(query)
                .chain(terms.iter().map(|term| {
                    self.term_query(Term::from_field_text(field, term), IndexRecordOption::Basic)
                }))
                .map(|query| (Occur::Should, query))
                .collect();
            Box::new(BooleanQuery::new(either))
        };
        let mut clauses = Vec::new();
        match completion {
            Completion::InOrder if !typing => {
                let terms = words
                    .iter()
                    .map(|word| Term::from_field_text(subject, word))
                    .collect::<Vec<_>>();
                clauses.push((Occur::Must, whole_phrase(terms)));
            }
            Completion::InOrder => {
                clauses.push((Occur::Must, autocomplete_subject_query(subject, words)));
            }
            Completion::CommonCompletions => {
                let (completions, cut) = &subject_completions;
                if !cut {
                    return Ok(None);
                }
                let head = &words[..last];
                let phrases = completions
                    .iter()
                    .map(|completion| -> (Occur, Box<dyn Query>) {
                        let terms = head
                            .iter()
                            .chain(std::iter::once(completion))
                            .map(|word| Term::from_field_text(subject, word))
                            .collect::<Vec<_>>();
                        (Occur::Should, whole_phrase(terms))
                    })
                    .collect();
                clauses.push((Occur::Must, Box::new(BooleanQuery::new(phrases))));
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
                    let term = self.autocomplete_word_query(subject, token, typed);
                    let alternate = words
                        .get(at + 1)
                        .filter(|next| is_street_type(next))
                        .and_then(|_| street_ordinal_number(token));
                    let term = match alternate {
                        Some(number) => Box::new(BooleanQuery::new(vec![
                            (Occur::Should, term),
                            (
                                Occur::Should,
                                self.autocomplete_word_query(subject, number, Typed::Whole),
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
                let of_subject = (0..words.len())
                    .map(|at| (Occur::Should, word(subject, at)))
                    .collect();
                clauses.push((Occur::Must, Box::new(BooleanQuery::new(of_subject))));
                for at in 0..words.len() {
                    let either: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
                        (Occur::Should, word(subject, at)),
                        (Occur::Should, word(self.fields.context_text, at)),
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
        clauses.extend(self.scope_clauses(filters));
        clauses.push(self.product_clause());
        clauses.push(self.parcel_clause());
        Ok(Some(Box::new(BooleanQuery::new(clauses))))
    }

    pub(super) fn common_completions(
        &self,
        field: Field,
        prefix: &str,
    ) -> Result<Option<(Vec<String>, bool)>> {
        let searcher = self.reader.searcher();
        let mut used = HashMap::<Vec<u8>, u64>::new();
        let mut overflow = false;
        self.visit_terms(
            &searcher,
            field,
            || tantivy_fst::automaton::AlwaysMatch,
            prefix.as_bytes(),
            None,
            &mut |key, documents| {
                if !key.starts_with(prefix.as_bytes()) {
                    return Ok(false);
                }
                *used.entry(key.to_vec()).or_default() += documents;
                overflow = used.len() > MAX_COMPLETION_SCAN;
                Ok(!overflow)
            },
        )?;
        if overflow {
            return Ok(None);
        }
        let cap = AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS as usize;
        let mut words = used.into_iter().collect::<Vec<_>>();
        let cut = words.len() > cap;
        words.sort_by(|(a, a_used), (b, b_used)| b_used.cmp(a_used).then_with(|| a.cmp(b)));
        words.truncate(cap);
        Ok(Some((
            words
                .into_iter()
                .filter_map(|(word, _)| String::from_utf8(word).ok())
                .collect(),
            cut,
        )))
    }

    pub(super) fn autocomplete_word_query(
        &self,
        field: Field,
        word: &str,
        typed: Typed<'_>,
    ) -> Box<dyn Query> {
        let mut alternatives = std::iter::once(word.to_string())
            .chain(lattice::other_forms(word))
            .map(|form| -> (Occur, Box<dyn Query>) {
                (
                    Occur::Should,
                    self.term_query(
                        Term::from_field_text(field, &form),
                        IndexRecordOption::WithFreqs,
                    ),
                )
            })
            .collect::<Vec<_>>();
        match typed {
            Typed::Whole => {}
            Typed::Prefix => alternatives.push((
                Occur::Should,
                self.word_prefix_query(
                    Term::from_field_text(field, word),
                    AUTOCOMPLETE_PREFIX_MAX_EXPANSIONS,
                ),
            )),
            Typed::Completions(completions) => {
                for completion in completions {
                    alternatives.push((
                        Occur::Should,
                        self.term_query(
                            Term::from_field_text(field, completion),
                            IndexRecordOption::Basic,
                        ),
                    ));
                }
            }
        }
        Box::new(BooleanQuery::new(alternatives))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_corpus::*;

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
