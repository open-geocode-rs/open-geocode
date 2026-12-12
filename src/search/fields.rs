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
        self.geocode_address_within(options, focus, bbox, &Request::new(self.budget))
    }

    pub(super) fn geocode_address_within(
        &self,
        options: &AddressGeocodeOptions,
        focus: Option<[f64; 2]>,
        bbox: Option<BoundingBox>,
        request: &Request,
    ) -> Result<Option<AddressGeocodeHit>> {
        let (query, hits) = self.geocode_address_candidates(options, focus, bbox, None, request)?;
        if number_reading::allows_retry(options.layer.as_deref(), hits.iter()) {
            for mut reading in self.listing().readings_as_stored(&options.address) {
                let alternative = AddressGeocodeOptions {
                    address: reading.query.clone(),
                    layer: Some(Layer::Address.as_str().to_owned()),
                    limit: DEFAULT_SEARCH_LIMIT,
                    ..options.clone()
                };
                let (_, retry) = self.geocode_address_candidates(
                    &alternative,
                    focus,
                    bbox,
                    Some(&mut reading),
                    request,
                )?;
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
        request: &Request,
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
        let judging = self.judging();
        let placer = judging.placer();
        let Variants {
            query,
            answers,
            numbered,
            plans,
            ..
        } = self.search_variants(
            address,
            &context,
            &Filters::new(options.layer.as_deref(), &options.countries, bbox),
            focus,
            limit.max(2),
            Parses::AddressLine,
            None,
            Retrieval::TextOnly,
            request,
            |offered| {
                let verdict = placer.judge(offered.stated, offered.hit, offered.request)?;
                let accepted = row_keeps(offered.plan, verdict, offered.hit);
                if accepted && let Some(reading) = reading.as_deref_mut() {
                    self.witness_number_reading(reading, offered)?;
                }
                Ok(accepted)
            },
        )?;
        let mut hits = answers
            .into_iter()
            .map(|answer| answer.hit)
            .collect::<Vec<_>>();
        if hits.is_empty() && options.layer.is_none() {
            let filters = Filters::new(None, &options.countries, bbox);
            hits = self.fallback(address, &context, &filters, focus, 2, request)?;
        }
        self.present(&mut hits, &plans, numbered)?;
        stated_country(&options.countries, &mut hits);
        Ok((query, hits))
    }

    pub(super) fn witness_number_reading(
        &self,
        reading: &mut number_reading::AddressVariant,
        offered: &Offered<'_>,
    ) -> Result<()> {
        let Offered {
            request,
            plan,
            stated,
            postcode,
            hit,
        } = *offered;
        if !reading.could_add_witness(hit) {
            return Ok(());
        }
        let ranking = plan_ranking(plan, &QueryWords::default(), None, postcode.clone());
        let Judged { hits, .. } = self.judging().judged(
            plan,
            Attempt::Scoped,
            &ranking,
            stated,
            vec![hit.clone()],
            request,
            1,
        )?;
        if let Some(hit) = hits.first() {
            reading.add_witness(hit);
        }
        Ok(())
    }
}

fn row_keeps(plan: &QueryPlan, verdict: Verdict, hit: &TextSearchHit) -> bool {
    let numbered = plan.house_number.is_some();
    let layer = hit.record.layer.as_str();
    let unnumbered_address = !numbered && layer == Layer::Address.as_str();
    let street_unconfirmed =
        numbered && layer == Layer::Street.as_str() && verdict.postcode == Some(Stand::Silent);
    hit.record.point.is_some()
        && !unnumbered_address
        && !street_unconfirmed
        && matches!(verdict.placement, Placement::Held | Placement::Detail)
}
