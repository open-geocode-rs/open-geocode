use super::*;
use crate::parse::lattice::{dictionary::same_admin_name, dictionary_key};

#[derive(Debug, Default)]
pub(super) struct Named {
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
