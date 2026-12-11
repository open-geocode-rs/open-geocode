use super::*;
use crate::parse::lattice::{dictionary::same_admin_name, dictionary_key};

#[derive(Debug, Default)]
pub(super) struct Named {
    number: Option<u32>,
    postcodes: Vec<String>,
    towns: Vec<String>,
}

impl Named {
    pub(super) fn of(plan: &QueryPlan) -> Self {
        let parts = |label: Label| {
            plan.context
                .iter()
                .filter(move |part| part.label == label)
                .map(|part| part.words.join(" "))
        };
        Self {
            number: plan.house_number.as_ref().map(|number| number.base),
            postcodes: parts(Label::Postcode)
                .filter_map(|postcode| letters(&postcode))
                .collect(),
            towns: parts(Label::Locality)
                .filter_map(|town| dictionary_key(&town))
                .collect(),
        }
    }

    fn postcode_is(&self, postcode: Option<&str>) -> bool {
        let Some(postcode) = postcode.and_then(letters) else {
            return false;
        };
        self.postcodes.iter().any(|named| {
            named.starts_with(postcode.as_str()) || postcode.starts_with(named.as_str())
        })
    }

    fn town_is(&self, locality: Option<&str>) -> bool {
        locality
            .and_then(dictionary_key)
            .is_some_and(|town| self.towns.iter().any(|named| same_admin_name(named, &town)))
    }

    pub(super) fn holds(&self, postcode: Option<&str>, locality: Option<&str>) -> bool {
        (self.postcodes.is_empty() && self.towns.is_empty())
            || (postcode.is_none() && locality.is_none())
            || self.postcode_is(postcode)
            || self.town_is(locality)
    }
}

fn letters(postcode: &str) -> Option<String> {
    compact_postcode(postcode)
        .map(|postcode| postcode_letters(&postcode))
        .filter(|postcode| !postcode.is_empty())
}

impl documents::Documents<'_> {
    pub(super) fn postcode_stretch(
        &self,
        plan: &QueryPlan,
        docs: &[DocId],
        found: &mut Vec<StructuredFound>,
    ) {
        let named = Named::of(plan);
        if named.number.is_some()
            || named.postcodes.is_empty()
            || !found.iter().any(|one| one.form == FORM_STREET)
        {
            return;
        }
        let inside = docs
            .iter()
            .filter(|&&doc| {
                self.doc_layer(doc) == Some(structured::LAYER_ADDRESS)
                    && named.postcode_is(Some(&self.doc_postcodes(doc).0))
            })
            .filter_map(|&doc| self.doc_point(doc))
            .map(|[lon, lat]| [dequantize(lon), dequantize(lat)])
            .take(STRETCH_POINTS)
            .collect::<Vec<_>>();
        let Some(middle) = road::road_middle(&largest_run(&inside)) else {
            return;
        };
        let nearest = found
            .iter()
            .enumerate()
            .filter(|(_, one)| one.form == FORM_STREET)
            .min_by(|(_, left), (_, right)| {
                road::planar_m(left.point, middle).total_cmp(&road::planar_m(right.point, middle))
            })
            .map(|(at, _)| at);
        let Some(nearest) =
            nearest.filter(|&at| road::planar_m(found[at].point, middle) <= road::ROAD_LINK_M)
        else {
            return;
        };
        let mut at = 0;
        found.retain(|one| {
            at += 1;
            one.form != FORM_STREET || at - 1 == nearest
        });
        if let Some(one) = found.iter_mut().find(|one| one.form == FORM_STREET) {
            one.point = middle;
            street_at(&mut one.hit.record, middle);
        }
    }
}

const STRETCH_POINTS: usize = 2_000;

fn largest_run(points: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut run_of = vec![usize::MAX; points.len()];
    let mut runs = Vec::<Vec<[f64; 2]>>::new();
    for start in 0..points.len() {
        if run_of[start] != usize::MAX {
            continue;
        }
        let run = runs.len();
        run_of[start] = run;
        let mut stack = vec![start];
        let mut members = Vec::new();
        while let Some(at) = stack.pop() {
            members.push(points[at]);
            for other in 0..points.len() {
                if run_of[other] == usize::MAX
                    && road::planar_m(points[at], points[other]) <= road::ROAD_LINK_M
                {
                    run_of[other] = run;
                    stack.push(other);
                }
            }
        }
        runs.push(members);
    }
    runs.into_iter().max_by_key(Vec::len).unwrap_or_default()
}
