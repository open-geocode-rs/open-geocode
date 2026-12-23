use super::*;

const MAX_ABBREVIATION_TEXTS: usize = 4;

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
        let limit = effective_limit(options.limit);
        let address = options.address.trim();
        if limit == 0 || address.is_empty() {
            return Ok(None);
        }

        let context = [
            ContextPart::of(Label::Locality, options.locality.as_deref()),
            ContextPart::of(Label::Region, options.region.as_deref()),
            ContextPart::of(Label::Postcode, options.postcode.as_deref()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        let filters = Filters::new(options.layer.as_deref(), &options.countries, bbox);
        let Variants {
            query,
            answers,
            numbered,
            plans,
            ..
        } = self.search_variants(
            address,
            &filters,
            focus,
            limit.max(2),
            Retrieval::AddressLine(&context),
            request,
        )?;
        let mut hits = answers
            .into_iter()
            .map(|answer| answer.hit)
            .collect::<Vec<_>>();
        hits = self.with_fallback(hits, address, &context, &filters, focus, 2, request)?;
        self.present(&mut hits, &plans, numbered)?;
        rate(self.confidence.as_ref(), &mut hits);
        hits.truncate(1);
        stated_country(&options.countries, &mut hits);
        Ok(hits
            .into_iter()
            .next()
            .map(|hit| AddressGeocodeHit { query, hit }))
    }

    pub(super) fn address_forms(
        &self,
        address: &str,
        layer: Option<&str>,
    ) -> Result<Vec<FormText>> {
        let mut forms = form_texts(address, layer);
        if forms.iter().any(|form| form.kind == FormKind::Variant)
            && self
                .listing()
                .readings_as_stored(address)
                .iter()
                .any(|reading| !reading.streets.is_empty())
        {
            forms.retain(|form| form.kind != FormKind::Variant);
        }
        forms.extend(
            self.abbreviation_texts(address)?
                .into_iter()
                .map(|text| FormText {
                    text,
                    kind: FormKind::Abbreviation,
                    number: None,
                }),
        );
        Ok(forms)
    }

    pub(super) fn abbreviation_texts(&self, query_text: &str) -> Result<Vec<String>> {
        let searcher = self.reader.searcher();
        let held = |form: &str| -> Result<bool> {
            for word in form.split(' ') {
                let term = Term::from_field_text(self.fields.content_text, word);
                if searcher.doc_freq(&term)? == 0 {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        let mut texts = Vec::new();
        for rewritten in lattice::abbreviation_texts(query_text) {
            if texts.len() == MAX_ABBREVIATION_TEXTS {
                break;
            }
            if held(rewritten.form)? {
                texts.push(rewritten.text);
            }
        }
        Ok(texts)
    }
}

pub(super) fn row_keeps(plan: &QueryPlan, verdict: Verdict, hit: &TextSearchHit) -> bool {
    let numbered = plan.house_number.is_some();
    let layer = hit.record.layer.as_str();
    let unnumbered_address = !numbered && layer == Layer::Address.as_str();
    let street_unconfirmed =
        numbered && layer == Layer::Street.as_str() && verdict.postcode == Some(Stand::Silent);
    hit.record.point.is_some()
        && !unnumbered_address
        && !street_unconfirmed
        && verdict.placement.is_held_or_beside()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbered_rows_keep_addresses_in_or_beside_the_town_and_need_evidence_for_streets() {
        use Placement::{Abroad, Beside, Detail, Held, Misstated, Outside, Postcode, Silent};
        let plan = QueryPlan {
            house_number: HouseNumber::parse("17"),
            ..QueryPlan::default()
        };
        let mut hit = TextSearchHit::of_record(1, crate::search::test_corpus::street_summary());
        hit.record.point = Some(Point {
            lon: 1.0,
            lat: 2.0,
            precision: PointPrecision::Point,
        });
        for placement in [
            Held, Detail, Beside, Silent, Postcode, Misstated, Outside, Abroad,
        ] {
            let verdict = Verdict {
                placement,
                country: None,
                region: None,
                district: None,
                town: None,
                detail: None,
                postcode: Some(Stand::Silent),
            };
            let held = matches!(placement, Held | Detail | Beside);
            hit.record.layer = Layer::Address.as_str().to_string();
            assert_eq!(row_keeps(&plan, verdict, &hit), held);
            assert!(!row_keeps(&QueryPlan::default(), verdict, &hit));
            hit.record.layer = Layer::Street.as_str().to_string();
            assert!(!row_keeps(&plan, verdict, &hit));
            assert_eq!(
                row_keeps(
                    &plan,
                    Verdict {
                        postcode: Some(Stand::Holds),
                        ..verdict
                    },
                    &hit
                ),
                held
            );
        }
    }
}
