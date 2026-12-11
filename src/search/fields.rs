use super::*;

impl TextSearcher {
    pub fn geocode_address(
        &self,
        options: &AddressGeocodeOptions,
    ) -> Result<Option<AddressGeocodeHit>> {
        self.geocode_address_scoped(options, None, None)
    }

    pub(crate) fn geocode_address_scoped(
        &self,
        options: &AddressGeocodeOptions,
        focus: Option<[f64; 2]>,
        bbox: Option<BoundingBox>,
    ) -> Result<Option<AddressGeocodeHit>> {
        let (query, hits) = self.geocode_address_candidates(options, focus, bbox, None)?;
        if number_reading::allows_retry(options.layer.as_deref(), hits.iter()) {
            for mut reading in self.listing().readings_as_stored(&options.address) {
                let alternative = AddressGeocodeOptions {
                    address: reading.query.clone(),
                    layer: Some(Layer::Address.as_str().to_owned()),
                    limit: DEFAULT_SEARCH_LIMIT,
                    ..options.clone()
                };
                let (_, retry) =
                    self.geocode_address_candidates(&alternative, focus, bbox, Some(&mut reading))?;
                if let Some(hit) = reading.unique_confirmed(retry) {
                    return Ok(Some(AddressGeocodeHit { query, hit }));
                }
            }
        }
        Ok(hits
            .into_iter()
            .next()
            .map(|hit| AddressGeocodeHit { query, hit }))
    }

    fn geocode_address_candidates(
        &self,
        options: &AddressGeocodeOptions,
        focus: Option<[f64; 2]>,
        bbox: Option<BoundingBox>,
        mut reading: Option<&mut number_reading::AddressVariant>,
    ) -> Result<(String, Vec<TextSearchHit>)> {
        let limit = effective_limit(options.limit);
        if limit == 0 {
            return Ok((options.address.clone(), Vec::new()));
        }

        let address = options.address.trim();
        if address.is_empty() {
            return Ok((options.address.clone(), Vec::new()));
        }

        let context = [
            ContextPart::of(Label::Locality, options.locality.as_deref()),
            ContextPart::of(Label::Region, options.region.as_deref()),
            ContextPart::of(Label::Postcode, options.postcode.as_deref()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        let areas = context
            .iter()
            .filter(|part| matches!(part.label, Label::Locality | Label::Region))
            .collect::<Vec<_>>();
        let known = self
            .queries()
            .known_area_words(areas.iter().flat_map(|part| &part.words))?;
        let postcode_text = context
            .iter()
            .find(|part| part.is_postcode())
            .map(|part| part.words.join(" "));
        let mut stated = Vec::new();
        for part in &areas {
            if let Some(area) =
                self.queries()
                    .stated_area(part, &known, postcode_text.as_deref())?
            {
                stated.push(area);
            }
        }
        let stated_localities = stated
            .iter()
            .filter(|area| area.label == Label::Locality)
            .cloned()
            .collect::<Vec<_>>();
        let places = self.judging().stated_places(&context);
        let Variants {
            query,
            mut hits,
            numbered,
            ..
        } = self.search_variants(
            address,
            &context,
            &Filters::new(options.layer.as_deref(), &options.countries, bbox),
            focus,
            limit.max(2),
            Parses::AddressLine,
            None,
            None,
            |session, plan, postcode, hit| {
                let stands_in =
                    plan.house_number.is_some() && hit.record.layer == Layer::Street.as_str();
                let in_postcode = match self.postcodes().postcode_agreement(hit, postcode)? {
                    Some(agrees) => agrees,
                    None => !stands_in || postcode.forms.is_empty(),
                };
                let unnumbered_address =
                    plan.house_number.is_none() && hit.record.layer == Layer::Address.as_str();
                let in_areas = match self.judging().region_agreement(hit, &places, session)? {
                    Some(false) => false,
                    Some(true) => self
                        .judging()
                        .area_agreement(hit, &stated_localities, postcode, session)?
                        .unwrap_or(stated_localities.is_empty()),
                    None => self
                        .judging()
                        .area_agreement(hit, &stated, postcode, session)?
                        .unwrap_or(stated.is_empty()),
                };
                let accepted =
                    hit.record.point.is_some() && !unnumbered_address && in_postcode && in_areas;
                if accepted && let Some(reading) = reading.as_deref_mut() {
                    self.witness_number_reading(reading, session, plan, postcode, hit)?;
                }
                Ok(accepted)
            },
        )?;
        if hits.is_empty() && options.layer.is_none() {
            let filters = Filters::new(None, &options.countries, bbox);
            hits = self.fallback(address, &context, &filters, focus, 2)?;
        }
        rate(self.confidence.as_ref(), &mut hits, numbered);
        stated_country(&options.countries, &mut hits);
        Ok((query, hits))
    }

    pub(super) fn witness_number_reading(
        &self,
        reading: &mut number_reading::AddressVariant,
        session: &Session,
        plan: &QueryPlan,
        postcode: &QueryPostcode,
        hit: &TextSearchHit,
    ) -> Result<()> {
        if !reading.could_add_witness(hit) {
            return Ok(());
        }
        let given = (!postcode.forms.is_empty()).then_some(postcode.exact.as_str());
        let (_, localities) = self.judging().localities_stated(plan, given)?;
        let ranking = plan_ranking(plan, &QueryWords::default(), None, postcode.clone());
        let Judged { hits, .. } = self.judging().judged(
            plan,
            Attempt::Scoped,
            &ranking,
            &localities,
            &self.judging().stated_places(&plan.context),
            vec![hit.clone()],
            session,
            1,
        )?;
        if let Some(hit) = hits.first() {
            reading.add_witness(hit);
        }
        Ok(())
    }
}
