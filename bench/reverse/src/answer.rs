use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::calibrate::Doubt;
use crate::truth::NamedLevel;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Format {
    Og,
    Photon,
    Pelias,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GivenHouse {
    pub street: String,
    pub number: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Given<T> {
    pub value: T,
    pub id: Option<String>,
    pub doubt: Doubt,
    pub tier: Option<String>,
}

impl<T> Given<T> {
    fn plain(value: T) -> Given<T> {
        Given {
            value,
            id: None,
            doubt: Doubt::UNKNOWN,
            tier: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Answer {
    pub house: Option<Given<GivenHouse>>,
    pub named: BTreeMap<NamedLevel, Given<String>>,
}

fn text(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl Format {
    pub(crate) fn read(self, body: &Value) -> Answer {
        match self {
            Format::Og => og(body),
            Format::Photon => photon(body),
            Format::Pelias => pelias(body),
        }
    }
}

struct Nearest {
    doubt: Doubt,
    tier: Option<String>,
}

impl Nearest {
    fn give<T>(&self, value: T) -> Given<T> {
        Given {
            value,
            id: None,
            doubt: self.doubt,
            tier: self.tier.clone(),
        }
    }
}

fn nearest(first: &Value, distance: Option<(&str, f64)>, tier: &str) -> Nearest {
    Nearest {
        doubt: distance
            .and_then(|(pointer, metres_per_unit)| {
                first
                    .pointer(pointer)
                    .and_then(Value::as_f64)
                    .and_then(|d| Doubt::known(d * metres_per_unit))
            })
            .unwrap_or(Doubt::UNKNOWN),
        tier: text(first, tier),
    }
}

fn og(body: &Value) -> Answer {
    let mut answer = Answer::default();
    let Some(first) = body.pointer("/features/0/properties") else {
        return answer;
    };
    let layer = text(first, "/layer");
    let near = nearest(first, Some(("/distance_m", 1.0)), "/accuracy");
    let addressed = matches!(layer.as_deref(), Some("address" | "interpolation"));
    let street = match layer.as_deref() {
        Some("address" | "interpolation") => text(first, "/address/street"),
        Some("street") => text(first, "/name"),
        _ => None,
    };
    if addressed && let Some(number) = text(first, "/address/housenumber") {
        answer.house = Some(near.give(GivenHouse {
            street: street.clone().unwrap_or_default(),
            number,
        }));
    }
    if let Some(street) = street {
        answer.named.insert(NamedLevel::Street, near.give(street));
    }
    for level in NamedLevel::AREAS {
        let context = first
            .get("context")
            .and_then(|context| context.get(level.name()))
            .or_else(|| (layer.as_deref() == Some(level.name())).then_some(first));
        if let Some(context) = context
            && let Some(name) = text(context, "/name")
        {
            let mut given = Given::plain(name);
            given.id = text(context, "/id");
            answer.named.insert(level, given);
        }
    }
    let postcode = body
        .pointer("/features")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|f| f.pointer("/properties/layer").and_then(Value::as_str) == Some("postcode"))
        .and_then(|f| text(f, "/properties/name"))
        .or_else(|| text(first, "/address/postcode"));
    if let Some(postcode) = postcode {
        answer
            .named
            .insert(NamedLevel::Postcode, Given::plain(postcode));
    }
    answer
}

fn fields(
    first: &Value,
    near: &Nearest,
    house: Option<(String, String)>,
    street: Option<String>,
    areas: &[(NamedLevel, &str)],
) -> Answer {
    let mut answer = Answer {
        house: house.map(|(street, number)| near.give(GivenHouse { street, number })),
        ..Answer::default()
    };
    if let Some(street) = street {
        answer.named.insert(NamedLevel::Street, near.give(street));
    }
    for &(level, pointer) in areas {
        if let Some(name) = text(first, pointer) {
            answer.named.insert(level, Given::plain(name));
        }
    }
    answer
}

fn photon(body: &Value) -> Answer {
    let Some(first) = body.pointer("/features/0/properties") else {
        return Answer::default();
    };
    let near = nearest(first, None, "/type");
    let kind = near.tier.as_deref();
    let street = text(first, "/street").or_else(|| {
        (kind == Some("street"))
            .then(|| text(first, "/name"))
            .flatten()
    });
    let house = text(first, "/housenumber")
        .map(|number| (text(first, "/street").unwrap_or_default(), number));
    let mut answer = fields(
        first,
        &near,
        house,
        street,
        &[
            (NamedLevel::Postcode, "/postcode"),
            (NamedLevel::Neighbourhood, "/locality"),
            (NamedLevel::Sublocality, "/district"),
            (NamedLevel::Locality, "/city"),
            (NamedLevel::District, "/county"),
            (NamedLevel::Region, "/state"),
            (NamedLevel::Country, "/country"),
        ],
    );
    let own_level = match kind {
        Some("city") => Some(NamedLevel::Locality),
        Some("state") => Some(NamedLevel::Region),
        _ => None,
    };
    if let Some(level) = own_level
        && let Some(name) = text(first, "/name")
    {
        answer
            .named
            .entry(level)
            .or_insert_with(|| Given::plain(name));
    }
    answer
}

fn pelias(body: &Value) -> Answer {
    let Some(first) = body.pointer("/features/0/properties") else {
        return Answer::default();
    };
    let near = nearest(first, Some(("/distance", 1000.0)), "/accuracy");
    let layer = text(first, "/layer");
    let street = match layer.as_deref() {
        Some("address") => text(first, "/street"),
        Some("street") => text(first, "/name"),
        _ => None,
    };
    let house = (layer.as_deref() == Some("address"))
        .then(|| text(first, "/housenumber"))
        .flatten()
        .map(|number| (text(first, "/street").unwrap_or_default(), number));
    fields(
        first,
        &near,
        house,
        street,
        &[
            (NamedLevel::Postcode, "/postalcode"),
            (NamedLevel::Neighbourhood, "/neighbourhood"),
            (NamedLevel::Sublocality, "/borough"),
            (NamedLevel::Locality, "/locality"),
            (NamedLevel::District, "/county"),
            (NamedLevel::Region, "/region"),
            (NamedLevel::Country, "/country"),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(a: &Answer) -> Vec<(&'static str, &str)> {
        a.named
            .iter()
            .map(|(l, g)| (l.name(), g.value.as_str()))
            .collect()
    }

    #[test]
    fn og_answers_take_the_house_and_street_from_the_nearest_record_and_areas_from_its_context() {
        let body = json!({"features": [
            {"properties": {"layer": "address", "accuracy": "rooftop", "name": "Dam 1",
              "address": {"street": "Dam", "housenumber": "1", "postcode": "1012JS"},
              "context": {"neighbourhood": {"id": "osm:relation:1", "name": "Burgwallen"},
                          "locality": {"id": "osm:relation:2", "name": "Amsterdam"},
                          "subregion": {"id": "osm:relation:3", "name": "Noord-Holland"},
                          "country": {"id": "osm:relation:4", "name": "Nederland", "code": "NL"}},
              "distance_m": 12.5}},
            {"properties": {"layer": "postcode", "name": "1012NP"}},
            {"properties": {"layer": "locality", "name": "Amsterdam"}}
        ]});
        let a = Format::Og.read(&body);
        let house = a.house.as_ref().unwrap();
        assert_eq!(
            house.value,
            GivenHouse {
                street: "Dam".into(),
                number: "1".into()
            }
        );
        assert_eq!(house.doubt, Doubt::known(12.5).unwrap());
        assert_eq!(house.tier.as_deref(), Some("rooftop"));
        assert_eq!(
            names(&a),
            [
                ("street", "Dam"),
                ("postcode", "1012NP"),
                ("neighbourhood", "Burgwallen"),
                ("locality", "Amsterdam"),
                ("subregion", "Noord-Holland"),
                ("country", "Nederland"),
            ]
        );
        assert_eq!(a.named[&NamedLevel::Street].doubt, house.doubt);
        assert_eq!(a.named[&NamedLevel::Locality].doubt, Doubt::UNKNOWN);
    }

    #[test]
    fn og_scores_the_address_postcode_when_no_postcode_feature_is_given() {
        let body = json!({"features": [{"properties": {
            "layer": "address", "address": {"postcode": "1012 JS"}
        }}]});
        assert_eq!(names(&Format::Og.read(&body)), [("postcode", "1012 JS")]);
    }

    #[test]
    fn an_og_street_answer_gives_a_street_and_no_house() {
        let body = json!({"features": [{"properties": {"layer": "street", "accuracy": "street",
            "name": "Dam", "address": {"housenumber": "9"}, "distance_m": 22.6}}]});
        let a = Format::Og.read(&body);
        assert_eq!(a.house, None);
        assert_eq!(names(&a), [("street", "Dam")]);
    }

    #[test]
    fn an_og_answer_that_is_itself_an_area_gives_that_level() {
        let body = json!({"features": [{"properties": {"layer": "country", "name": "Nederland",
            "context": {}}}]});
        assert_eq!(names(&Format::Og.read(&body)), [("country", "Nederland")]);
        assert_eq!(Format::Og.read(&json!({"features": []})), Answer::default());
    }

    #[test]
    fn photon_area_hits_use_their_own_name_when_context_omits_it() {
        let city = json!({"features": [{"properties": {"type": "city", "name": "Amsterdam",
            "state": "Noord-Holland", "country": "Nederland"}}]});
        let answer = Format::Photon.read(&city);
        assert_eq!(answer.house, None);
        assert_eq!(
            names(&answer),
            [
                ("locality", "Amsterdam"),
                ("region", "Noord-Holland"),
                ("country", "Nederland"),
            ]
        );

        let state =
            json!({"features": [{"properties": {"type": "state", "name": "Noord-Holland"}}]});
        assert_eq!(
            names(&Format::Photon.read(&state)),
            [("region", "Noord-Holland")]
        );

        let named_city = json!({"features": [{"properties": {"type": "city", "name": "Amsterdam",
            "city": "Gemeente Amsterdam"}}]});
        assert_eq!(
            names(&Format::Photon.read(&named_city)),
            [("locality", "Gemeente Amsterdam")]
        );

        let street = json!({"features": [{"properties": {"type": "street", "name": "Dam"}}]});
        assert_eq!(names(&Format::Photon.read(&street)), [("street", "Dam")]);
    }

    #[test]
    fn photon_and_pelias_answers_map_their_fields_to_levels() {
        let photon = json!({"features": [{"properties": {"type": "house", "housenumber": "1",
            "street": "Dam", "postcode": "1012 JS", "city": "Amsterdam", "state": "Noord-Holland",
            "country": "Nederland"}}]});
        let a = Format::Photon.read(&photon);
        assert_eq!(a.house.as_ref().unwrap().value.number, "1");
        assert_eq!(a.house.as_ref().unwrap().doubt, Doubt::UNKNOWN);
        assert_eq!(
            names(&a),
            [
                ("street", "Dam"),
                ("postcode", "1012 JS"),
                ("locality", "Amsterdam"),
                ("region", "Noord-Holland"),
                ("country", "Nederland"),
            ]
        );
        let pelias = json!({"features": [{"properties": {"layer": "address", "accuracy": "point",
            "housenumber": "1", "street": "Dam", "postalcode": "1012JS", "locality": "Amsterdam",
            "region": "Noord-Holland", "country": "Nederland", "distance": 0.5}}]});
        let a = Format::Pelias.read(&pelias);
        assert_eq!(
            a.house.as_ref().unwrap().doubt,
            Doubt::known(500.0).unwrap()
        );
        assert_eq!(a.house.as_ref().unwrap().tier.as_deref(), Some("point"));
        assert_eq!(names(&a)[0], ("street", "Dam"));
    }
}
