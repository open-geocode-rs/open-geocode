pub(crate) mod fieldmask;
pub(crate) mod google;
pub(crate) mod here;
pub(crate) mod hours;
pub(crate) mod mapbox;
pub(crate) mod position;
pub(crate) mod precisely;
pub(crate) mod route;
pub(crate) mod time_zone;
pub(crate) mod usps;

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use serde_json::Value;

use crate::{
    api::{ForwardCollection, ForwardFeature, PartMatch, QueryMatch, ReverseCollection},
    http::{
        house,
        problem::Problem,
        request_id::Logged,
        server::{self, AppState},
    },
    pack::ids::{self, RecordId},
    record::Layer,
};

pub(crate) fn utc_date_time(seconds: u64) -> String {
    let (year, month, day) =
        civil_date_from_unix_days(i64::try_from(seconds / 86_400).unwrap_or(i64::MAX));
    let of_day = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

fn civil_date_from_unix_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .nest("/compat/google", google::router())
        .nest("/compat/mapbox", mapbox::router())
        .nest("/compat/here", here::router())
        .nest("/compat/precisely", precisely::router())
}

pub(crate) fn encode_id(common: &crate::api::Common) -> String {
    encode_parts(&common.id, Some(common.layer), &common.label)
}

pub(crate) fn encode_parts(id: &str, layer: Option<Layer>, label: &str) -> String {
    OgRef::of(id, layer, label).encode()
}

pub(crate) fn encode_area_id(area: &crate::api::ContextArea) -> String {
    encode_parts(&area.id, None, &area.name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OgRef {
    Catalogued {
        id: RecordId<'static>,
        layer: Option<Layer>,
    },
    Labelled {
        id: String,
        layer: Option<Layer>,
        label: String,
    },
}

fn catalogued_id(id: &str, layer: Option<Layer>) -> Option<RecordId<'static>> {
    if matches!(layer, Some(Layer::Address | Layer::Interpolation)) {
        return None;
    }
    ids::parse(id).ok().flatten().map(RecordId::into_owned)
}

const SEPARATOR: char = '\n';

const OG_ID_PREFIX: &str = "og_";

impl OgRef {
    fn of(id: &str, layer: Option<Layer>, label: &str) -> Self {
        let layer = layer.filter(|layer| !layer.is_context());
        match catalogued_id(id, layer) {
            Some(id) => Self::Catalogued { id, layer },
            None => Self::Labelled {
                id: id.to_string(),
                layer,
                label: label.to_string(),
            },
        }
    }

    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Catalogued { id, .. } => id.as_str(),
            Self::Labelled { id, .. } => id,
        }
    }

    pub(crate) fn layer(&self) -> Option<Layer> {
        match self {
            Self::Catalogued { layer, .. } | Self::Labelled { layer, .. } => *layer,
        }
    }

    fn label(&self) -> Option<&str> {
        match self {
            Self::Catalogued { .. } => None,
            Self::Labelled { label, .. } => Some(label),
        }
    }

    fn encode(&self) -> String {
        let mut text = self.id().to_string();
        if self.layer().is_some() || self.label().is_some() {
            text.push(SEPARATOR);
            text.push_str(self.layer().map_or("", Layer::as_str));
        }
        if let Some(label) = self.label() {
            text.push(SEPARATOR);
            text.push_str(label);
        }
        let mut reference = String::from(OG_ID_PREFIX);
        URL_SAFE_NO_PAD.encode_string(text, &mut reference);
        reference
    }
}

pub(crate) fn decode_id(vendor_id: &str) -> Option<OgRef> {
    let id = vendor_id.trim();
    let payload = id.strip_prefix(OG_ID_PREFIX).unwrap_or(id);
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let mut parts = text.splitn(3, SEPARATOR);
    let id = parts.next()?;
    if id.split(':').count() < 3 {
        return None;
    }
    let layer = match parts.next() {
        None | Some("") => None,
        Some(layer) => Some(Layer::parse(layer)?),
    };
    Some(match parts.next() {
        Some(label) => OgRef::Labelled {
            id: id.to_string(),
            layer,
            label: label.to_string(),
        },
        None => OgRef::Catalogued {
            id: catalogued_id(id, layer)?,
            layer,
        },
    })
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Args(Vec<(&'static str, String)>);

impl From<Vec<(&'static str, String)>> for Args {
    fn from(pairs: Vec<(&'static str, String)>) -> Self {
        Self(pairs)
    }
}

impl Args {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn nearest_house(lon: impl Into<String>, lat: impl Into<String>) -> Self {
        Self::new()
            .set("lon", lon)
            .set("lat", lat)
            .set("radius", radius(NEAREST_HOUSE_RADIUS_M))
    }

    pub(crate) fn set(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.0.push((name, value.into()));
        self
    }

    pub(crate) fn maybe(self, name: &'static str, value: Option<impl Into<String>>) -> Self {
        match value {
            Some(value) => self.set(name, value),
            None => self,
        }
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    fn copied(&self) -> Self {
        Self(self.0.clone())
    }

    fn with(&self, name: &'static str, value: String) -> Self {
        let mut args = Self(
            self.0
                .iter()
                .filter(|(key, _)| *key != name)
                .cloned()
                .collect(),
        );
        args.0.push((name, value));
        args
    }

    fn query<T: serde::de::DeserializeOwned>(
        &self,
    ) -> Result<Query<T>, axum::extract::rejection::QueryRejection> {
        let encoded = serde_urlencoded::to_string(&self.0).unwrap_or_default();
        let uri = format!("/?{encoded}")
            .parse()
            .unwrap_or_else(|_| axum::http::Uri::from_static("/"));
        Query::try_from_uri(&uri)
    }
}

pub(crate) fn name_joined_areas(pack: &crate::pack::Reader, context: &mut crate::api::Context) {
    let Some(languages) = place_languages(pack, context) else {
        return;
    };
    let areas = [
        &mut context.neighbourhood,
        &mut context.sublocality,
        &mut context.locality,
        &mut context.subdistrict,
        &mut context.district,
        &mut context.subregion,
        &mut context.region,
        &mut context.country,
    ];
    let joined = |name: &str| name.contains('/');
    for area in areas.into_iter().flatten() {
        if !joined(&area.name) {
            continue;
        }
        let parts = area.name.split('/').map(str::trim).collect::<Vec<_>>();
        let names = pack.names_by_language(area.record_id);
        let local = parts
            .iter()
            .find(|part| {
                names
                    .iter()
                    .any(|(code, name)| languages.contains(code) && name == *part)
            })
            .map(|part| (*part).to_string());
        if let Some(local) = local {
            let joined = std::mem::replace(&mut area.name, local);
            area.local_name.get_or_insert(joined);
        }
    }
}

fn speaking(pack: &crate::pack::Reader, area: &crate::api::ContextArea) -> Option<Vec<String>> {
    let local = area.local_name.as_deref().unwrap_or(&area.name);
    if local.contains('/') {
        return None;
    }
    let names = pack.names_by_language(area.record_id);
    let speaking = names
        .iter()
        .filter(|(_, name)| name == local)
        .map(|(code, _)| code.clone())
        .collect::<Vec<_>>();
    (!speaking.is_empty()).then_some(speaking)
}

fn place_languages(
    pack: &crate::pack::Reader,
    context: &crate::api::Context,
) -> Option<Vec<String>> {
    let mut languages: Option<Vec<String>> = None;
    for area in context.areas() {
        let Some(spoken) = speaking(pack, area) else {
            continue;
        };
        languages = Some(match languages {
            None => spoken,
            Some(held) => {
                let narrowed = held
                    .iter()
                    .filter(|code| spoken.contains(code))
                    .cloned()
                    .collect::<Vec<_>>();
                if narrowed.is_empty() { held } else { narrowed }
            }
        });
        if languages.as_ref().is_some_and(|held| held.len() == 1) {
            break;
        }
    }
    languages
}

pub(crate) fn place_language(
    pack: &crate::pack::Reader,
    context: &crate::api::Context,
) -> Option<String> {
    let named_in = |code: &str| {
        context.areas().any(|area| {
            speaking(pack, area).is_some_and(|spoken| spoken.iter().any(|held| held == code))
        })
    };
    let defaults = context
        .areas()
        .map(|area| pack.default_languages(area.record_id).collect::<Vec<_>>())
        .find(|defaults| !defaults.is_empty())
        .unwrap_or_default();
    if let Some(code) = defaults.into_iter().find(|code| named_in(code)) {
        return Some(code.to_string());
    }
    match place_languages(pack, context)?.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

pub(crate) fn without_kind(name: &str) -> String {
    let Some(key) = crate::util::fold::search_key(name) else {
        return name.to_string();
    };
    let words = name.split_whitespace().collect::<Vec<_>>();
    let mut best: Option<String> = None;
    for alias in crate::parse::lattice::dictionary::admin_aliases(&key) {
        for start in 0..words.len() {
            for end in start + 1..=words.len() {
                let span = words[start..end].join(" ");
                if (end - start) < words.len()
                    && crate::util::fold::search_key(&span).as_deref() == Some(alias.as_str())
                    && best.as_ref().is_none_or(|kept| span.len() > kept.len())
                {
                    best = Some(span);
                }
            }
        }
    }
    best.unwrap_or_else(|| name.to_string())
}

pub(crate) fn match_parts(found: QueryMatch) -> [Option<PartMatch>; 7] {
    [
        found.housenumber,
        found.street,
        found.unit,
        found.locality,
        found.region,
        found.postcode,
        found.country,
    ]
}

pub(crate) fn best_matches(features: &mut Vec<crate::api::ForwardFeature>) {
    fn rank(part: Option<PartMatch>) -> u8 {
        match part {
            Some(PartMatch::Matched) => 0,
            Some(PartMatch::Partial) => 1,
            Some(PartMatch::Unmatched) | None => 2,
        }
    }
    let Some(first) = features
        .first()
        .and_then(|feature| feature.properties.matched)
        .filter(|found| !found.is_empty())
        .map(match_parts)
    else {
        return;
    };
    if first.contains(&Some(PartMatch::Unmatched)) {
        return;
    }
    features.retain(|feature| {
        feature.properties.matched.is_some_and(|found| {
            match_parts(found)
                .iter()
                .zip(&first)
                .all(|(part, best)| best.is_none() || rank(*part) <= rank(*best))
        })
    });
    let held = features
        .iter()
        .filter(|feature| feature.properties.common.layer.is_context())
        .flat_map(|feature| feature.properties.common.context.areas())
        .map(|area| area.record_id)
        .collect::<std::collections::HashSet<_>>();
    features.retain(|feature| {
        let common = &feature.properties.common;
        !(common.layer.is_context() && common.record_id.is_some_and(|id| held.contains(&id)))
    });
}

fn with_street_postcode(address: &mut crate::api::Address, street_postcode: Option<&String>) {
    if address.postcode.is_none() {
        address.postcode = street_postcode.cloned();
    }
}

pub(crate) mod native {
    use super::*;
    pub(super) use crate::http::house::ask_again;

    fn local_forward(
        state: &AppState,
        asked: bool,
        mut found: ForwardCollection,
    ) -> ForwardCollection {
        for feature in &mut found.features {
            as_vendors_write(state, asked, &mut feature.properties.common);
        }
        only_what_is_stated(&mut found);
        found
    }

    pub(crate) fn only_what_is_stated(found: &mut ForwardCollection) {
        for feature in &mut found.features {
            let properties = &mut feature.properties;
            crate::api::leave_out_what_is_near(&mut properties.common, &mut properties.highlights);
        }
    }

    pub(crate) fn only_what_is_stated_around(found: &mut ReverseCollection) {
        for feature in &mut found.features {
            crate::api::leave_out_what_is_near(&mut feature.properties.common, &mut []);
        }
    }

    fn as_vendors_write(state: &AppState, asked: bool, common: &mut crate::api::Common) {
        if !asked {
            name_joined_areas(state.pack(), &mut common.context);
        }
        with_street_postcode(
            &mut common.address,
            common
                .street_postcode
                .as_ref()
                .or(common.zcta_postcode.as_ref()),
        );
    }

    async fn one_per_house<C, A, Fut>(
        args: Args,
        most: usize,
        features: fn(&mut C) -> &mut Vec<A>,
        run: impl Fn(Args) -> Fut,
    ) -> Result<C, Problem>
    where
        A: house::Answer,
        Fut: std::future::Future<Output = Result<C, Problem>>,
    {
        let asked = args
            .get("limit")
            .and_then(|limit| limit.parse::<usize>().ok());
        let mut ask = asked.unwrap_or(0);
        loop {
            let mut found = run(args.with("limit", ask.to_string())).await?;
            let answers = features(&mut found);
            let held = answers.len();
            house::one_per_house(answers);
            let Some(asked) = asked else {
                return Ok(found);
            };
            if let Some(more) = ask_again(asked, ask, held, answers.len(), most) {
                ask = more;
            } else {
                answers.truncate(asked);
                return Ok(found);
            }
        }
    }

    pub(crate) async fn geocode(
        state: &AppState,
        args: Args,
    ) -> Result<ForwardCollection, Problem> {
        let args_lang = args.get("lang").is_some();
        one_per_house(
            args,
            crate::http::bounds::MAX_SEARCH_LIMIT,
            |found: &mut ForwardCollection| &mut found.features,
            |args| async move { Ok(server::geocode(State(state.clone()), args.query()).await?.0) },
        )
        .await
        .map(|found| local_forward(state, args_lang, found))
    }

    pub(crate) async fn places(state: &AppState, args: Args) -> Result<ForwardCollection, Problem> {
        let args_lang = args.get("lang").is_some();
        server::places(State(state.clone()), args.query())
            .await
            .map(|json| local_forward(state, args_lang, json.0))
    }

    pub(crate) async fn autocomplete(
        state: &AppState,
        args: Args,
    ) -> Result<ForwardCollection, Problem> {
        let args_lang = args.get("lang").is_some();
        server::autocomplete_lookup(state.clone(), args.query())
            .await
            .map(|found| local_forward(state, args_lang, found))
    }

    pub(crate) async fn search(state: &AppState, args: Args) -> Result<ForwardCollection, Problem> {
        let limit = args
            .get("limit")
            .and_then(|limit| limit.parse::<usize>().ok())
            .filter(|limit| *limit > 0);
        let query = args.get("q").map(str::to_owned);
        let mut addresses = geocode(state, args.copied()).await?;
        let places = self::places(state, args).await?.features;
        let limit = limit.unwrap_or_else(|| addresses.features.len().max(places.len()));
        addresses.features.retain(|feature| {
            names_answer(feature)
                || query
                    .as_deref()
                    .is_some_and(|query| names_block_address(feature, query))
        });
        addresses.features = merge_search_results(addresses.features, places, query.as_deref());
        let mut seen = std::collections::HashSet::new();
        addresses.features.retain(|feature| {
            let common = &feature.properties.common;
            seen.insert((common.id.clone(), common.layer))
        });
        addresses.features.truncate(limit);
        Ok(addresses)
    }

    fn merge_search_results(
        mut addresses: Vec<ForwardFeature>,
        places: Vec<ForwardFeature>,
        query: Option<&str>,
    ) -> Vec<ForwardFeature> {
        use crate::{util::fold::search_key, util::street_words::expand_address_abbreviations};

        let qualified_query = query.filter(|_| !places.is_empty()).and_then(|query| {
            let lowercase = query.to_ascii_lowercase();
            let (subject, location) = lowercase
                .split_once(" near ")
                .or_else(|| lowercase.split_once(" in "))?;
            let subject = expand_address_abbreviations(&search_key(subject)?);
            let location: Vec<_> = location.split(',').filter_map(search_key).collect();
            (!location.is_empty()).then_some((subject, location, search_key(query)))
        });
        let Some((subject, location, full_query)) = qualified_query else {
            addresses.extend(places);
            return addresses;
        };

        let names_subject = |hit: &ForwardFeature| {
            let common = &hit.properties.common;
            let name = search_key(&common.name);
            name == full_query
                || [name, common.address.street.as_deref().and_then(search_key)]
                    .into_iter()
                    .flatten()
                    .any(|name| expand_address_abbreviations(&name) == subject)
        };
        if addresses.iter().any(names_subject) {
            addresses.extend(places);
            return addresses;
        }

        let (mut qualified_places, other_places): (Vec<_>, Vec<_>) =
            places.into_iter().partition(|feature| {
                let common = &feature.properties.common;
                if common.layer != Layer::Poi {
                    return false;
                }
                let address = &common.address;
                let names: Vec<_> = common
                    .context
                    .areas()
                    .map(|area| area.name.as_str())
                    .chain(address.areas.iter().map(String::as_str))
                    .chain(
                        [
                            &address.place,
                            &address.locality,
                            &address.region,
                            &address.country,
                        ]
                        .into_iter()
                        .filter_map(|name| name.as_deref()),
                    )
                    .filter_map(search_key)
                    .collect();
                location.iter().all(|part| names.contains(part))
            });
        qualified_places.extend(addresses);
        qualified_places.extend(other_places);
        qualified_places
    }

    fn names_answer(feature: &ForwardFeature) -> bool {
        feature.properties.matched.as_ref().is_some_and(|found| {
            let own = match feature.properties.common.layer {
                Layer::Locality | Layer::Neighbourhood | Layer::District | Layer::Place => {
                    found.locality
                }
                Layer::Region => found.region,
                Layer::Postcode => found.postcode,
                Layer::Country => found.country,
                _ => found.street,
            };
            own == Some(PartMatch::Matched)
                && match_parts(*found)
                    .iter()
                    .all(|part| *part != Some(PartMatch::Unmatched))
        })
    }

    fn names_block_address(feature: &ForwardFeature, query: &str) -> bool {
        use crate::{record::Layer, util::text::normalize_for_compare};

        let properties = &feature.properties;
        let common = &properties.common;
        let address = &common.address;
        if common.layer != Layer::Address
            || properties.fallback
            || address.street.is_some()
            || address.areas.is_empty()
            || address.block_parts().is_none()
        {
            return false;
        }

        let mut query_parts = query.split([',', '、', '，']).map(normalize_for_compare);
        if query_parts.next().as_deref() != Some(normalize_for_compare(&common.name).as_str()) {
            return false;
        }
        let mut qualifiers = common.label.split(',').skip(1).map(normalize_for_compare);
        query_parts
            .all(|part| !part.is_empty() && qualifiers.next().as_deref() == Some(part.as_str()))
    }

    pub(crate) async fn reverse(
        state: &AppState,
        args: Args,
    ) -> Result<ReverseCollection, Problem> {
        let args_lang = args.get("lang").is_some();
        one_per_house(
            args,
            crate::http::bounds::MAX_SEARCH_LIMIT,
            |found: &mut ReverseCollection| &mut found.features,
            |args| async move { Ok(server::reverse(State(state.clone()), args.query()).await?.0) },
        )
        .await
        .map(|mut found| {
            for feature in &mut found.features {
                as_vendors_write(state, args_lang, &mut feature.properties.common);
            }
            only_what_is_stated_around(&mut found);
            found
        })
    }

    pub(crate) async fn landmarks(
        state: &AppState,
        point: [f64; 2],
        radius_m: f64,
        limit: usize,
        lang: Option<String>,
        except: &str,
    ) -> Result<Vec<ForwardFeature>, Problem> {
        let args = Args::new()
            .set("limit", crate::http::bounds::MAX_SEARCH_LIMIT.to_string())
            .set("focus", format!("{},{}", point[0], point[1]))
            .set("radius", radius_m.to_string())
            .maybe("lang", lang);
        let found = of_categories(state, crate::categories::keys(), args).await?;
        let records = state.pack().records();
        let mut ranked = found
            .features
            .into_iter()
            .filter(|feature| feature.properties.common.id != except)
            .map(|feature| {
                let prominence = feature
                    .properties
                    .common
                    .record_id
                    .and_then(|id| records.prominence(id).ok().flatten())
                    .unwrap_or_default();
                (prominence, feature)
            })
            .collect::<Vec<_>>();
        let distance = |feature: &ForwardFeature| feature.properties.distance_m.unwrap_or(f64::MAX);
        ranked.sort_by(|(left, a), (right, b)| {
            right.cmp(left).then(distance(a).total_cmp(&distance(b)))
        });
        Ok(ranked
            .into_iter()
            .take(limit)
            .map(|(_, feature)| feature)
            .collect())
    }

    pub(crate) async fn of_categories(
        state: &AppState,
        categories: Vec<&'static str>,
        args: Args,
    ) -> Result<ForwardCollection, Problem> {
        let args_lang = args.get("lang").is_some();
        server::of_categories(State(state.clone()), categories, args.query())
            .await
            .map(|json| local_forward(state, args_lang, json.0))
    }

    pub(crate) async fn by_id(
        state: &AppState,
        named: &OgRef,
        lang: Option<&str>,
    ) -> Result<Option<ForwardFeature>, Problem> {
        Ok(lookup(state, named, lang)
            .await?
            .and_then(|collection| collection.features.into_iter().next()))
    }

    pub(crate) async fn lookup(
        state: &AppState,
        named: &OgRef,
        lang: Option<&str>,
    ) -> Result<Option<ForwardCollection>, Problem> {
        let label = match named {
            OgRef::Labelled { label, .. } => label,
            OgRef::Catalogued { id, .. } => {
                return match places(
                    state,
                    Args::new().set("ids", id.as_str()).maybe("lang", lang),
                )
                .await
                {
                    Ok(mut collection) => {
                        keep_named(&mut collection, named);
                        Ok(Some(collection))
                    }
                    Err(problem) if problem.status() == 400 => Ok(None),
                    Err(problem) => Err(problem),
                };
            }
        };
        let args = Args::new()
            .set("q", label)
            .set("limit", LABEL_CANDIDATES.to_string())
            .maybe("lang", lang);
        let mut collection = match geocode(state, args).await {
            Ok(collection) => collection,
            Err(problem) if problem.status() == 400 => return Ok(None),
            Err(problem) => return Err(problem),
        };
        keep_named(&mut collection, named);
        Ok(Some(collection))
    }

    pub(crate) fn keep_named(collection: &mut ForwardCollection, named: &OgRef) {
        let same_id = |feature: &ForwardFeature| feature.properties.common.id == named.id();
        let same_label = |feature: &ForwardFeature| {
            Some(feature.properties.common.label.as_str()) == named.label()
        };
        let mut features = std::mem::take(&mut collection.features);
        features.retain(|feature| {
            named
                .layer()
                .is_none_or(|layer| feature.properties.common.layer == layer)
        });
        let at = features
            .iter()
            .position(|feature| same_id(feature) && same_label(feature))
            .or_else(|| features.iter().position(same_id))
            .or_else(|| features.iter().position(same_label));
        collection.features = at
            .and_then(|at| features.into_iter().nth(at))
            .into_iter()
            .collect();
    }

    pub(crate) const LABEL_CANDIDATES: usize = 10;
}

#[derive(Debug)]
pub(crate) struct VendorError {
    pub(crate) status: StatusCode,
    pub(crate) body: Value,
    pub(crate) cause: Option<Problem>,
}

impl VendorError {
    pub(crate) fn new(status: StatusCode, body: Value) -> Self {
        Self {
            status,
            body,
            cause: None,
        }
    }

    pub(crate) fn caused_by(mut self, problem: Problem) -> Self {
        self.cause = Some(problem);
        self
    }
}

impl IntoResponse for VendorError {
    fn into_response(self) -> Response {
        let mut response = (self.status, axum::Json(self.body)).into_response();
        if let Some(problem) = self.cause {
            if let Some(seconds) = problem.retry_after() {
                response
                    .headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, HeaderValue::from(seconds));
            }
            response.extensions_mut().insert(Logged(problem));
        }
        response
    }
}

pub(crate) fn channel_body(chunks: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>) -> Body {
    let stream = futures_util::stream::unfold(chunks, |mut chunks| async move {
        chunks.recv().await.map(|chunk| (chunk, chunks))
    });
    Body::from_stream(stream.fuse())
}

pub(crate) fn read_record<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(crate) fn country_code(context: &crate::api::Context) -> Option<&str> {
    context.country.as_ref()?.code.as_deref()
}

pub(crate) fn in_territory(common: &crate::api::Common, asked: impl Fn(&str) -> bool) -> bool {
    common.territories.iter().any(|code| asked(code.as_str()))
}

pub(crate) const NEAREST_HOUSE_RADIUS_M: f64 = 150.0;

pub(crate) fn radius(metres: f64) -> String {
    metres
        .clamp(
            crate::reverse::DEFAULT_RADIUS_M,
            crate::reverse::MAX_RADIUS_M,
        )
        .to_string()
}

pub(crate) fn postal_town<'a>(
    stated: Option<&'a str>,
    town: Option<&'a str>,
    around: &[Option<&str>],
) -> Option<&'a str> {
    let names_the_town_or_an_area_around_it = |stated: &str| {
        let mut held = around.iter().chain([&town]).flatten();
        held.any(|area| area.eq_ignore_ascii_case(stated))
    };
    stated
        .filter(|stated| town.is_none() || !names_the_town_or_an_area_around_it(stated))
        .or(town)
}

pub(crate) fn postal_town_of<'a>(
    address: &'a crate::api::Address,
    context: &'a crate::api::Context,
) -> Option<&'a str> {
    let name =
        |area: &'a Option<crate::api::ContextArea>| area.as_ref().map(|area| area.name.as_str());
    postal_town(
        address.locality.as_deref(),
        name(&context.locality),
        &[
            name(&context.subdistrict),
            name(&context.district),
            name(&context.subregion),
            name(&context.region),
        ],
    )
}

pub(crate) fn town_of<'a>(
    address: &'a crate::api::Address,
    context: &'a crate::api::Context,
) -> Option<&'a str> {
    let town = context.locality.as_ref().map(|area| area.name.as_str());
    town.or(address.locality.as_deref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaceInTown {
    Part,
    TownOfItsOwn,
    NoOtherTown,
}

impl PlaceInTown {
    pub(crate) fn of(common: &crate::api::Common) -> Self {
        let context = &common.context;
        let is_this = |area: &Option<crate::api::ContextArea>| {
            area.as_ref().is_some_and(|area| area.id == common.id)
        };
        Self::read(
            common.layer,
            &common.name,
            common.bbox,
            context.locality.as_ref().map(|town| town.name.as_str()),
            [
                &context.region,
                &context.subregion,
                &context.district,
                &context.subdistrict,
            ]
            .into_iter()
            .any(is_this),
        )
    }

    pub(crate) fn read(
        layer: Layer,
        name: &str,
        bbox: Option<[f64; 4]>,
        town: Option<&str>,
        is_the_district_around_the_town: bool,
    ) -> Self {
        let inside_another_town = !is_the_district_around_the_town
            && town.is_some_and(|town| !town.trim().eq_ignore_ascii_case(name.trim()));
        let is_mapped_as_an_area = bbox.is_some();
        match layer {
            Layer::Locality | Layer::District if inside_another_town && is_mapped_as_an_area => {
                Self::Part
            }
            Layer::Locality if inside_another_town => Self::TownOfItsOwn,
            _ => Self::NoOtherTown,
        }
    }

    pub(crate) fn shown_layer(self, layer: Layer) -> Layer {
        match self {
            Self::Part => Layer::Neighbourhood,
            Self::TownOfItsOwn | Self::NoOtherTown => layer,
        }
    }
}

pub(crate) fn us_street(address: &crate::api::Address) -> Option<String> {
    let street = address.street.as_deref()?;
    let parts = address.street_parts.as_ref();
    Some(usps::display_street(
        parts.map_or(street, |parts| parts.name.as_str()),
        parts.and_then(|parts| parts.prefix.as_deref()),
        parts.and_then(|parts| parts.kind.as_deref()),
        parts.and_then(|parts| parts.suffix.as_deref()),
    ))
}

pub(crate) fn postal_lines(
    layer: Layer,
    address: &crate::api::Address,
    context: &crate::api::Context,
) -> Vec<String> {
    let mut written = address.clone();
    written.locality = postal_town_of(address, context).map(str::to_string);
    if country_code(context) == Some("US") {
        written.street = us_street(address).or(written.street);
    }
    crate::address_template::lines::address_lines(layer, &written, context)
}

#[cfg(test)]
mod tests {
    use crate::pack::fixture::PackFixture;

    use std::sync::LazyLock;

    use axum::body::Body;

    use super::*;
    use crate::{
        http::test_reply::{get, get_json, send},
        test_support::TempDir,
    };

    static STATED_NAMES: LazyLock<TempDir> = LazyLock::new(|| {
        let dir = TempDir::new("compat-stated-names");
        crate::http::server::router_tests::write_stated_names_pack(&dir.join("pack"));
        dir
    });

    static DEFAULTS: LazyLock<TempDir> = LazyLock::new(|| {
        let dir = TempDir::new("compat-defaults");
        write_defaults_pack(&dir.join("pack"));
        dir
    });

    #[test]
    fn an_area_is_named_without_the_word_for_its_kind() {
        assert_eq!(without_kind("Suffolk County"), "Suffolk");
        assert_eq!(without_kind("Landkreis Oder-Spree"), "Oder-Spree");
        assert_eq!(without_kind("Freistaat Bayern"), "Bayern");
        assert_eq!(without_kind("Berlin"), "Berlin");
        assert_eq!(without_kind("County Cork"), "Cork");
        assert_eq!(without_kind("Statesville"), "Statesville");
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "a test fills an optional area with it"
    )]
    fn area(name: &str, code: Option<&str>) -> Option<crate::api::ContextArea> {
        Some(crate::api::ContextArea {
            id: format!("osm:relation:{}", name.len()),
            name: name.to_string(),
            code: code.map(str::to_string),
            translations: None,
            source: None,
            record_id: 0,
            settlement_name: false,
            local_name: None,
            wikidata: None,
            plate_code: None,
            census_code: None,
        })
    }

    fn house(number: &str, street: &str, locality: &str, postcode: &str) -> crate::api::Address {
        crate::api::Address {
            housenumber: Some(number.to_string()),
            street: Some(street.to_string()),
            locality: Some(locality.to_string()),
            postcode: Some(postcode.to_string()),
            ..crate::api::Address::default()
        }
    }

    #[test]
    fn an_address_stating_no_postcode_takes_the_one_its_street_agrees_on() {
        let filled = |postcode: Option<&str>, street: Option<&str>| {
            let mut address = crate::api::Address {
                postcode: postcode.map(str::to_string),
                ..house("1", "Redondo Street", "San Francisco", "")
            };
            with_street_postcode(&mut address, street.map(str::to_string).as_ref());
            address.postcode
        };
        assert_eq!(filled(None, Some("94124")).as_deref(), Some("94124"));
        assert_eq!(
            filled(Some("94134"), Some("94124")).as_deref(),
            Some("94134"),
            "the source's own postcode stands"
        );
        assert_eq!(filled(None, None), None);
    }

    #[test]
    fn og_is_asked_again_only_while_it_can_answer_more_houses() {
        assert_eq!(native::ask_again(3, 3, 3, 2, 50), Some(6));
        assert_eq!(native::ask_again(3, 3, 3, 3, 50), None);
        assert_eq!(native::ask_again(3, 6, 5, 2, 50), None);
        assert_eq!(native::ask_again(15, 15, 15, 9, 20), Some(20));
        assert_eq!(native::ask_again(20, 20, 20, 9, 20), None);
    }

    #[test]
    fn postal_lines_are_rendered_in_the_town_the_address_states() {
        let vienna = crate::api::Context {
            sublocality: area("Leopoldstadt", None),
            locality: area("Wien", None),
            country: area("Austria", Some("AT")),
            ..crate::api::Context::default()
        };
        assert_eq!(
            postal_lines(
                Layer::Address,
                &house("42", "Heinestraße", "Leopoldstadt", "1020"),
                &vienna
            ),
            ["Heinestraße 42", "1020 Leopoldstadt", "Austria"]
        );
        let paris = crate::api::Context {
            sublocality: area("Paris 2e Arrondissement", None),
            locality: area("Paris", None),
            country: area("France", Some("FR")),
            ..crate::api::Context::default()
        };
        assert_eq!(
            postal_lines(
                Layer::Address,
                &house("5", "Rue Daunou", "Paris 2e Arrondissement", "75002"),
                &paris
            ),
            ["5 Rue Daunou", "75002 Paris 2e Arrondissement", "France"]
        );
        let boston = crate::api::Context {
            locality: area("Boston", None),
            region: area("Massachusetts", Some("US-MA")),
            country: area("United States", Some("US")),
            ..crate::api::Context::default()
        };
        assert_eq!(
            postal_lines(
                Layer::Address,
                &house("240", "Washington Street", "BOSTON", "02108"),
                &boston
            ),
            ["240 Washington St", "Boston, MA 02108", "United States"]
        );
    }

    #[tokio::test]
    async fn a_country_named_in_several_languages_takes_the_places_own() {
        use crate::http::server::router_tests::state_for;
        let pack = STATED_NAMES.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let q = "q=67%20Route%20de%20la%20T%C3%A9l%C3%A9cabine";
        let here = get_json(&router, &format!("/compat/here/v1/geocode?{q}")).await;
        assert_eq!(
            here["items"][0]["address"]["countryName"], "Suisse",
            "{here}"
        );
        let mapbox = get_json(
            &router,
            &format!("/compat/mapbox/search/geocode/v6/forward?{q}"),
        )
        .await;
        assert_eq!(
            mapbox["features"][0]["properties"]["context"]["country"]["name"], "Suisse",
            "{mapbox}"
        );
        let german = get_json(&router, &format!("/compat/here/v1/geocode?{q}&lang=de")).await;
        assert_eq!(
            german["items"][0]["address"]["countryName"], "Schweiz",
            "{german}"
        );
    }

    #[tokio::test]
    async fn every_vendor_finds_a_place_under_its_country_and_under_its_territory() {
        use crate::{
            country::CountryCode,
            http::server::router_tests::state_for,
            http::test_records::{address, house, place, poi},
            pack::{RecordContext, enclosing::AreaTags},
            record::{PlaceLayer, context::AdminContextTuple},
        };
        use serde_json::json;

        let dir = TempDir::new("compat-territory");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let (lon, lat) = (-66.11, 18.46);
        let mut areas = Vec::new();
        let mut area = |tier, name, id| {
            let area = place(id, name, "admin_level:4", [lon, lat]);
            writer.add_area(tier, area, &mut areas).expect("area")
        };
        let country = area(PlaceLayer::Country, "United States", 1);
        let region = area(PlaceLayer::Region, "Puerto Rico", 2);
        let code = |code| CountryCode::parse(code).expect("code");
        writer.set_country_codes([(country, code("US"))].into());
        let territory = AreaTags {
            territory: Some(code("PR")),
            ..AreaTags::default()
        };
        writer.set_area_tags([(region, territory)].into());
        let context = RecordContext {
            admin_context: AdminContextTuple::from_tiers(areas),
            ..RecordContext::default()
        };
        let home = house(3, [lon, lat], address("10", "Calle Luna"));
        let cafe = poi(4, "Quillby", "amenity:cafe", [lon, lat]);
        for record in [home.into(), cafe.into()] {
            writer.add(&record, Some(context.clone())).expect("record");
        }
        writer.finish().expect("finish");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);

        let key = encode_parts(
            "osm:node:3",
            Some(Layer::Address),
            "10 Calle Luna, Puerto Rico",
        );
        let answers = async |alpha2: &str, alpha3: &str| {
            let here = |rest: &str| {
                let uri = format!("/compat/here/v1/{rest}&in=countryCode:{alpha3}");
                (uri, None, "/items")
            };
            let mapbox = |rest: &str| {
                let uri = format!("/compat/mapbox/search/{rest}&country={alpha2}");
                (uri, None, "/features")
            };
            let precisely = |path: &str, body: Value, results| {
                (format!("/compat/precisely/v1/{path}"), Some(body), results)
            };
            let point = json!({"longitude": lon, "latitude": lat, "country": alpha3});
            let mut found = Vec::new();
            for (uri, body, at) in [
                here(&format!("discover?q={lat},{lon}&at={lat},{lon}")),
                here(&format!("discover?q=quillby&at={lat},{lon}")),
                here(&format!("browse?at={lat},{lon}")),
                here(&format!("autosuggest?q=quillby&at={lat},{lon}")),
                here("autocomplete?q=calle+luna"),
                here("geocode?q=10+calle+luna"),
                mapbox(&format!(
                    "geocode/v6/reverse?longitude={lon}&latitude={lat}"
                )),
                mapbox("geocode/v6/forward?q=10+calle+luna"),
                mapbox(&format!(
                    "searchbox/v1/reverse?longitude={lon}&latitude={lat}"
                )),
                mapbox("searchbox/v1/forward?q=quillby"),
                mapbox(&format!("searchbox/v1/category/cafe?proximity={lon},{lat}")),
                (
                    "/compat/mapbox/search/geocode/v6/batch".to_string(),
                    Some(json!([{"longitude": lon, "latitude": lat, "country": alpha2}])),
                    "/batch/0/features",
                ),
                precisely(
                    "geocode",
                    json!({"addresses": [
                        {"addressLines": ["10 Calle Luna"], "country": alpha3}
                    ]}),
                    "/responses/0/results",
                ),
                precisely(
                    "autocomplete",
                    json!({"address": {"addressLines": ["10 Calle Lun"], "country": alpha3}}),
                    "/response/predictions",
                ),
                precisely(
                    "reverse-geocode",
                    json!({"locations": [point]}),
                    "/responses/0/results",
                ),
                precisely(
                    "lookup",
                    json!({"keys": [{"key": key, "type": "PB_KEY", "country": alpha3}]}),
                    "/responses/0/results",
                ),
                precisely(
                    "proximity-search",
                    json!({"preferences": {"dataset": "osm"}, "location": point}),
                    "/response/results",
                ),
            ] {
                let request = match body {
                    None => get(&uri),
                    Some(body) => axum::http::Request::post(&uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .expect("request"),
                };
                let reply = send(&router, request).await.json();
                let results = reply.pointer(at).and_then(Value::as_array).cloned();
                found.push((uri, results.unwrap_or_else(|| panic!("no {at} in {reply}"))));
            }
            found
        };
        let of_country = answers("US", "USA").await;
        let of_territory = answers("PR", "PRI").await;
        let of_neither = answers("FR", "FRA").await;
        for ((country, territory), (uri, neither)) in
            of_country.iter().zip(&of_territory).zip(of_neither)
        {
            assert!(!country.1.is_empty(), "{}", country.0);
            assert_eq!(territory.1, country.1, "{}", territory.0);
            assert_eq!(neither, [] as [Value; 0], "{uri}");
        }
    }

    #[tokio::test]
    async fn no_vendor_answer_gives_a_place_the_street_it_only_stands_near() {
        use crate::http::server::router_tests::state_for;
        use crate::http::test_records::{address, house, poi};
        use axum::http::Request;

        let dir = TempDir::new("compat-near");
        let pack = dir.join("pack");
        let mut writer = PackFixture::create(&pack).expect("writer");
        let cafe = poi(1, "Quillby", "amenity:cafe", [0.0, 0.0]);
        writer.add(&cafe.into(), None).expect("cafe");
        let beside = house(2, [0.0001, 0.0], address("12", "Kestrelstraat"));
        writer.add(&beside.into(), None).expect("house");
        writer.finish().expect("finish");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let own = get_json(&router, "/places?q=quillby").await;
        assert_eq!(
            own["features"][0]["properties"]["label"],
            "Quillby, Kestrelstraat"
        );
        let (here, boxed) = ("/compat/here/v1", "/compat/mapbox/search/searchbox/v1");
        let mut asked = [
            format!("{here}/discover?q=quillby&at=0,0"),
            format!("{here}/browse?categories=100&at=0,0"),
            format!("{here}/autosuggest?q=quillby&at=0,0"),
            format!("{boxed}/forward?q=quillby&proximity=0,0"),
            format!("{boxed}/suggest?q=quillby&proximity=0,0&session_token=1"),
            format!("{boxed}/category/cafe?proximity=0,0"),
            format!("{boxed}/reverse?longitude=0&latitude=0&types=poi"),
        ]
        .map(get)
        .into_iter()
        .collect::<Vec<_>>();
        let circle = serde_json::json!({
            "circle": {"center": {"latitude": 0.0, "longitude": 0.0}, "radius": 500.0}
        });
        let precisely = serde_json::json!({
            "address": {"addressLines": ["quillby"]},
            "preferences": {"includePOI": true}
        });
        for (uri, body) in [
            (
                "google/v1/places:searchText",
                serde_json::json!({"textQuery": "quillby"}),
            ),
            (
                "google/v1/places:autocomplete",
                serde_json::json!({"input": "quillby"}),
            ),
            (
                "google/v1/places:searchNearby",
                serde_json::json!({"locationRestriction": circle}),
            ),
            ("precisely/v1/autocomplete", precisely),
        ] {
            let request = Request::post(format!("/compat/{uri}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request");
            asked.push(request);
        }
        let mut named = 0;
        for request in asked {
            let uri = request.uri().to_string();
            let reply = send(&router, request).await;
            assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.text());
            let answer = reply.text();
            assert!(!answer.contains("Kestrelstraat"), "{uri}: {answer}");
            named += usize::from(answer.contains("Quillby"));
        }
        assert!(named >= 9, "{named} answers hold the place");
    }

    #[tokio::test]
    async fn a_local_name_is_in_the_language_its_place_speaks() {
        use crate::http::server::router_tests::state_for;
        let pack = STATED_NAMES.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let get = |uri: String| get_json(&router, uri);
        let q = "addressQuery=1%20Marienplatz";
        let languages = |answer: &Value| {
            let result = &answer["results"][0];
            let mut seen = result["addressComponents"]
                .as_array()
                .expect("components")
                .iter()
                .map(|component| {
                    (
                        component["types"][0].as_str().expect("a type").to_string(),
                        component["languageCode"].as_str().map(str::to_string),
                    )
                })
                .collect::<Vec<_>>();
            seen.push((
                "postalAddress".to_string(),
                result["postalAddress"]["languageCode"]
                    .as_str()
                    .map(str::to_string),
            ));
            seen
        };
        let local = get(format!("/compat/google/v4/geocode/address?{q}")).await;
        let of = |seen: &[(String, Option<String>)], kind: &str| {
            seen.iter()
                .find(|(found, _)| found == kind)
                .and_then(|(_, code)| code.clone())
        };
        let seen = languages(&local);
        assert_eq!(of(&seen, "route").as_deref(), Some("de"), "{local}");
        assert_eq!(of(&seen, "country").as_deref(), Some("de"), "{local}");
        assert_eq!(of(&seen, "postalAddress").as_deref(), Some("de"), "{local}");
        assert_eq!(of(&seen, "street_number"), None, "{local}");
        assert_eq!(of(&seen, "postal_code"), None, "{local}");
        let english = get(format!(
            "/compat/google/v4/geocode/address?{q}&languageCode=en"
        ))
        .await;
        let seen = languages(&english);
        assert_eq!(of(&seen, "country").as_deref(), Some("en"), "{english}");
        assert_eq!(of(&seen, "route").as_deref(), Some("de"), "{english}");
        let swiss = "addressQuery=67%20Route%20de%20la%20T%C3%A9l%C3%A9cabine";
        for asked in ["", "&languageCode=de"] {
            let answer = get(format!("/compat/google/v4/geocode/address?{swiss}{asked}")).await;
            assert_eq!(of(&languages(&answer), "route"), None, "{answer}");
        }
    }

    fn write_defaults_pack(dir: &std::path::Path) {
        use crate::geo::point_geometry;
        use crate::{
            http::test_records::{address, place},
            pack::RecordContext,
            record::{
                AddressComponents, AddressRecord, LocationPrecision, ObjectType, PlaceLayer,
                Record, SourceProvenance,
            },
        };
        let mut writer = PackFixture::create(dir).expect("writer");
        let mut area = |layer, name: &str, id: i64| {
            let record = Record::Place(layer, place(id, name, "admin_level:4", [-122.08, 37.42]));
            writer.add(&record, None).expect("area")
        };
        let country = area(PlaceLayer::Country, "United States", 1);
        let state = area(PlaceLayer::Region, "California", 2);
        let county = area(PlaceLayer::District, "Rhein-Hunsrück-Kreis", 3);
        let town = area(PlaceLayer::Locality, "Mountain View", 4);
        let paris = area(PlaceLayer::District, "Paris", 5);
        let named = |names: &[(&str, &str)]| {
            names
                .iter()
                .map(|(code, name)| (code.to_string(), name.to_string()))
                .collect::<Vec<_>>()
        };
        writer.set_language_names(
            [
                (
                    country,
                    named(&[
                        ("en", "United States"),
                        ("jam", "United States"),
                        ("fr", "États-Unis"),
                    ]),
                ),
                (town, named(&[("oc", "Mountain View"), ("zh", "山景城")])),
                (
                    state,
                    named(&[
                        ("en", "California"),
                        ("jam", "California"),
                        ("es", "California"),
                        ("fr", "Californie"),
                    ]),
                ),
            ]
            .into_iter()
            .collect(),
        );
        writer.set_default_languages([(country, "en".to_string())].into_iter().collect());
        let canada = write_towns_within_towns(&mut writer, country);
        writer.set_country_codes(
            [(country, "US"), (canada, "CA")]
                .map(|(area, code)| {
                    let code = crate::country::CountryCode::parse(code).expect("code");
                    (area, code)
                })
                .into_iter()
                .collect(),
        );
        writer.set_plate_codes([(county, "SIM".to_string())].into_iter().collect());
        writer.set_subdivision_codes([(paris, "FR-75C".to_string())].into_iter().collect());
        let context = Some(RecordContext {
            admin_context: crate::record::context::AdminContextTuple::from_tiers([
                (PlaceLayer::Country, country),
                (PlaceLayer::Region, state),
                (PlaceLayer::District, county),
                (PlaceLayer::Locality, town),
            ]),
            ..Default::default()
        });
        let house = AddressRecord {
            building: Some(crate::record::Building {
                name: Some("Google Building 41".to_string()),
            }),
            access: Vec::new(),
            disputed: false,
            street_postcodes: Vec::new(),
            address: AddressComponents {
                postcode: Some("94043".to_string()),
                ..address("1600", "Amphitheatre Parkway")
            },
            geometry: point_geometry(-122.084, 37.422),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, 10),
        };
        writer
            .add(&house.clone().into(), context.clone())
            .expect("house");
        let door = crate::geo::Entrance::of_tag(Some("main"), -122.09, 37.43)
            .into_iter()
            .collect::<Vec<_>>();
        let front = AddressRecord {
            building: None,
            access: door,
            address: AddressComponents {
                number: "7".to_string(),
                street: Some("Door Street".to_string()),
                ..house.address.clone()
            },
            geometry: point_geometry(-122.09, 37.43),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, 11),
            ..house.clone()
        };
        let rivoli = AddressRecord {
            building: None,
            access: Vec::new(),
            address: AddressComponents {
                number: "5".to_string(),
                street: Some("Rue Daunou".to_string()),
                ..house.address.clone()
            },
            geometry: point_geometry(-122.07, 37.41),
            location_precision: LocationPrecision::Point,
            source: SourceProvenance::osm(ObjectType::Node, 12),
            ..house
        };
        let in_paris = Some(RecordContext {
            admin_context: crate::record::context::AdminContextTuple::from_tiers([(
                PlaceLayer::District,
                paris,
            )]),
            ..Default::default()
        });
        writer.add(&rivoli.into(), in_paris).expect("paris house");
        writer.add(&front.into(), context).expect("front door");
        write_nested_areas(&mut writer);
        writer.finish().expect("finish");
    }

    fn write_towns_within_towns(
        writer: &mut crate::pack::fixture::PackFixture,
        united_states: u64,
    ) -> u64 {
        use crate::{
            geo::Extent,
            http::test_records::place,
            pack::RecordContext,
            record::{PlaceLayer, Record},
        };
        let mut extents = Vec::new();
        let mut town = |layer,
                        name: &str,
                        id: i64,
                        at: [f64; 2],
                        half_side: Option<f64>,
                        within: &[(PlaceLayer, u64)]| {
            let context = (!within.is_empty()).then(|| RecordContext {
                admin_context: crate::record::context::AdminContextTuple::from_tiers(
                    within.iter().copied(),
                ),
                ..Default::default()
            });
            let record = Record::Place(layer, place(id, name, "admin_level:8", at));
            let record_id = writer.add(&record, context).expect("town");
            extents.extend(half_side.map(|half| {
                let sides = [at[0] - half, at[1] - half, at[0] + half, at[1] + half];
                let extent = Extent::from_sides(sides.map(|side| (side * 1e7) as i32));
                (record_id, extent)
            }));
            record_id
        };
        let canada = town(PlaceLayer::Country, "Canada", 201, [-96.0, 60.0], None, &[]);
        let toronto = town(
            PlaceLayer::Locality,
            "Toronto",
            202,
            [-79.4, 43.7],
            Some(0.4),
            &[(PlaceLayer::Country, canada)],
        );
        town(
            PlaceLayer::Locality,
            "Scarborough",
            203,
            [-79.25, 43.77],
            Some(0.1),
            &[
                (PlaceLayer::Country, canada),
                (PlaceLayer::Locality, toronto),
            ],
        );
        let new_york = town(
            PlaceLayer::Locality,
            "City of New York",
            204,
            [-73.9, 40.7],
            Some(0.4),
            &[(PlaceLayer::Country, united_states)],
        );
        let in_new_york = [
            (PlaceLayer::Country, united_states),
            (PlaceLayer::Locality, new_york),
        ];
        town(
            PlaceLayer::District,
            "Brooklyn",
            205,
            [-73.95, 40.65],
            Some(0.1),
            &in_new_york,
        );
        town(
            PlaceLayer::Locality,
            "Gotham",
            206,
            [-74.0, 40.71],
            None,
            &in_new_york,
        );
        let trois_rivieres = town(
            PlaceLayer::Locality,
            "Trois-Rivières",
            207,
            [-72.6, 46.35],
            Some(0.3),
            &[(PlaceLayer::Country, canada)],
        );
        town(
            PlaceLayer::Locality,
            "Trois-Rivières",
            208,
            [-72.55, 46.34],
            Some(0.05),
            &[
                (PlaceLayer::Country, canada),
                (PlaceLayer::Locality, trois_rivieres),
            ],
        );
        for (place, id) in generated_places().into_iter().zip(300..) {
            let within = std::iter::once((PlaceLayer::Country, canada))
                .chain(place.town.map(|named| {
                    let town = if named == "Toronto" {
                        toronto
                    } else {
                        trois_rivieres
                    };
                    (PlaceLayer::Locality, town)
                }))
                .collect::<Vec<_>>();
            town(
                place.tier,
                &place.name,
                id,
                [-100.0 + 0.1 * (id - 300) as f64, 55.0],
                place.is_area.then_some(0.01),
                &within,
            );
        }
        write_areas_around_houses(writer, canada, &mut extents);
        writer.set_extents(extents);
        canada
    }

    const NESTS: usize = 30;

    fn write_areas_around_houses(
        writer: &mut crate::pack::fixture::PackFixture,
        canada: u64,
        extents: &mut Vec<(u64, crate::geo::Extent)>,
    ) {
        use crate::{
            geo::Extent,
            http::test_records::{address, house, place},
            pack::RecordContext,
            record::{PlaceLayer, Record, context::AdminContextTuple},
        };
        const TIERS: [PlaceLayer; 6] = [
            PlaceLayer::Region,
            PlaceLayer::District,
            PlaceLayer::SubDistrict,
            PlaceLayer::Locality,
            PlaceLayer::SubLocality,
            PlaceLayer::Neighbourhood,
        ];
        let mut random = crate::util::random::SplitMix64(2760);
        for nest in 0..NESTS {
            let at = [-100.0 + nest as f64, 65.0];
            let depth = 2 + random.below(3);
            let mut holder_of = TIERS.map(|_| random.below(depth));
            holder_of.sort_unstable();
            if random.coin() {
                let moved = random.below(TIERS.len());
                holder_of[moved] = random.below(depth);
            }
            let mut within = vec![(PlaceLayer::Country, canada)];
            for level in 0..depth {
                let held = || {
                    let tiers = TIERS.into_iter().zip(holder_of);
                    tiers.filter(|(_, holder)| *holder == level)
                };
                let Some((layer, _)) = held().next() else {
                    continue;
                };
                let id = 1000 + (nest * 10 + level) as i64;
                let name = format!("Nest {nest} Area {level}");
                let area = Record::Place(layer, place(id, &name, "admin_level:8", at));
                let around = RecordContext {
                    admin_context: AdminContextTuple::from_tiers(within.iter().copied()),
                    ..Default::default()
                };
                let record_id = writer.add(&area, Some(around)).expect("area");
                let half = 0.2 / f64::from(1 << level);
                let sides = [at[0] - half, at[1] - half, at[0] + half, at[1] + half];
                let sides = sides.map(|side| (side * 1e7) as i32);
                extents.push((record_id, Extent::from_sides(sides)));
                within.extend(held().map(|(tier, _)| (tier, record_id)));
            }
            let context = RecordContext {
                admin_context: AdminContextTuple::from_tiers(within),
                ..Default::default()
            };
            let home = house(2000 + nest as i64, at, address("7", "Nest Street"));
            writer.add(&home.into(), Some(context)).expect("house");
        }
    }

    #[tokio::test]
    async fn no_area_around_a_house_names_an_area_it_holds_as_the_one_around_it() {
        use crate::http::server::router_tests::state_for;
        let pack = DEFAULTS.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let side = |bbox: &Value, at: usize| bbox[at].as_f64().expect("side");
        let (mut areas, mut parents) = (0, 0);
        for nest in 0..NESTS {
            let uri = format!("/reverse?lat=65&lon={}", nest as f64 - 100.0);
            let answer = get_json(&router, uri).await;
            let features = answer["features"].as_array().expect("features");
            let box_of = |id: &Value| {
                features
                    .iter()
                    .map(|feature| &feature["properties"])
                    .find(|properties| properties["id"] == *id)
                    .map(|properties| &properties["bbox"])
                    .filter(|bbox| !bbox.is_null())
            };
            for properties in features.iter().map(|feature| &feature["properties"]) {
                let Some(own) = box_of(&properties["id"]) else {
                    continue;
                };
                areas += 1;
                let around = properties["context"].as_object().expect("context");
                for bbox in around.values().filter_map(|area| box_of(&area["id"])) {
                    assert!(side(bbox, 0) < side(own, 0), "{properties}");
                    parents += 1;
                }
            }
        }
        assert!(areas > NESTS && parents > NESTS, "{areas} {parents}");
    }

    struct GeneratedPlace {
        name: String,
        tier: crate::record::PlaceLayer,
        is_area: bool,
        town: Option<&'static str>,
    }

    fn generated_places() -> Vec<GeneratedPlace> {
        use crate::record::PlaceLayer;
        const PLACES: usize = 40;
        const SYLLABLES: [&str; 8] = ["bra", "kel", "dun", "mor", "fis", "gow", "zat", "lup"];
        let mut random = crate::util::random::SplitMix64(276);
        (0..PLACES)
            .map(|at| GeneratedPlace {
                name: [at / 8, at % 8, (at * 3 + 1) % 8, (at * 5 + at / 8) % 8]
                    .map(|syllable| SYLLABLES[syllable])
                    .concat(),
                tier: [
                    PlaceLayer::District,
                    PlaceLayer::Locality,
                    PlaceLayer::SubLocality,
                    PlaceLayer::Neighbourhood,
                ][random.below(4)],
                is_area: random.coin(),
                town: [None, Some("Toronto"), Some("Trois-Rivières")][random.below(3)],
            })
            .collect()
    }

    #[tokio::test]
    async fn no_vendor_answer_contradicts_itself_about_the_town_of_a_place() {
        use crate::record::PlaceLayer;
        for place in generated_places() {
            let GeneratedPlace {
                name,
                tier,
                is_area,
                town,
            } = &place;
            let case = format!("{name} {tier:?} area:{is_area} in {town:?}");
            let [google, here, mapbox, precisely] = asked_of_every_vendor(name, "CAN").await;

            let components = google_components(&google);
            let of_type = |wanted: &str| {
                components
                    .iter()
                    .filter(|(kind, _)| *kind == wanted)
                    .map(|(_, text)| *text)
                    .collect::<Vec<_>>()
            };
            let google_type = google["types"][0].as_str().expect("type");
            let here_type = here["localityType"].as_str();
            let mapbox_type = mapbox["feature_type"].as_str().expect("type");
            let precisely_type = precisely["location"]["explanation"]["type"].as_str();
            if google_type == "locality" {
                let others = of_type("locality");
                assert!(others.iter().all(|text| text == name), "{case} {google}");
            }
            if here_type == Some("city") {
                assert_eq!(here["address"]["city"], *name, "{case} {here}");
            }
            if mapbox_type == "place" {
                assert_eq!(mapbox["context"]["place"]["name"], *name, "{case} {mapbox}");
            }
            if precisely_type == Some("TOWN_CENTROID") {
                let city = &precisely["address"]["city"]["longName"];
                assert_eq!(city, name, "{case} {precisely}");
            }

            let part = *is_area && *tier != PlaceLayer::Neighbourhood && town.is_some();
            assert_eq!(google_type == "sublocality", part, "{case} {google}");
            assert_eq!(mapbox_type == "locality", part, "{case} {mapbox}");
            if let Some(town) = town.filter(|_| part) {
                assert_eq!(of_type("sublocality"), [name.as_str()], "{case} {google}");
                assert_eq!(of_type("locality"), [town], "{case} {google}");
                assert_eq!(here_type, Some("district"), "{case} {here}");
                assert_eq!(here["address"]["district"], *name, "{case} {here}");
                assert_eq!(here["address"]["city"], town, "{case} {here}");
                assert_eq!(
                    mapbox["context"]["locality"]["name"], *name,
                    "{case} {mapbox}"
                );
                assert_eq!(mapbox["context"]["place"]["name"], town, "{case} {mapbox}");
                let address = &precisely["address"];
                assert_eq!(
                    address["neighborhood"]["longName"], *name,
                    "{case} {precisely}"
                );
                assert_eq!(address["city"]["longName"], town, "{case} {precisely}");
            }
        }
    }

    async fn asked_of_every_vendor(name: &str, country: &str) -> [Value; 4] {
        use crate::http::server::router_tests::state_for;
        let pack = DEFAULTS.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let q = name.replace(' ', "%20").replace('è', "%C3%A8");
        let google = get_json(
            &router,
            format!("/compat/google/v4/geocode/address?addressQuery={q}"),
        )
        .await;
        let here = get_json(&router, format!("/compat/here/v1/geocode?q={q}")).await;
        let mapbox = get_json(
            &router,
            format!("/compat/mapbox/search/geocode/v6/forward?q={q}"),
        )
        .await;
        let body = serde_json::json!({"addresses": [{"addressLines": [name], "country": country}]});
        let request = axum::http::Request::post("/compat/precisely/v1/geocode")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        let precisely = send(&router, request).await.json();
        [
            google["results"][0].clone(),
            here["items"][0].clone(),
            mapbox["features"][0]["properties"].clone(),
            precisely["responses"][0]["results"][0].clone(),
        ]
    }

    fn google_components(result: &Value) -> Vec<(&str, &str)> {
        result["addressComponents"]
            .as_array()
            .expect("components")
            .iter()
            .map(|component| {
                (
                    component["types"][0].as_str().expect("type"),
                    component["longText"].as_str().expect("text"),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn a_town_area_inside_a_larger_town_is_a_part_of_it_to_every_vendor() {
        for (name, town, country, alpha3) in [
            ("Scarborough", "Toronto", "Canada", "CAN"),
            ("Brooklyn", "City of New York", "United States", "USA"),
        ] {
            let [google, here, mapbox, precisely] = asked_of_every_vendor(name, alpha3).await;
            assert_eq!(
                google["types"],
                serde_json::json!(["sublocality", "political"]),
                "{google}"
            );
            assert_eq!(
                google_components(&google),
                [
                    ("sublocality", name),
                    ("locality", town),
                    ("country", country)
                ],
                "{google}"
            );
            assert_eq!(
                (
                    &google["postalAddress"]["sublocality"],
                    &google["postalAddress"]["locality"]
                ),
                (&serde_json::json!(name), &serde_json::json!(town)),
                "{google}"
            );

            assert_eq!(here["resultType"], "locality", "{here}");
            assert_eq!(here["localityType"], "district", "{here}");
            assert_eq!(here.get("administrativeAreaType"), None, "{here}");
            assert_eq!(here["address"]["district"], name, "{here}");
            assert_eq!(here["address"]["city"], town, "{here}");
            assert_eq!(here["address"].get("county"), None, "{here}");

            assert_eq!(mapbox["feature_type"], "locality", "{mapbox}");
            let context = &mapbox["context"];
            assert_eq!(context["locality"]["name"], name, "{mapbox}");
            assert_eq!(
                context["locality"]["mapbox_id"], mapbox["mapbox_id"],
                "{mapbox}"
            );
            assert_eq!(context["place"]["name"], town, "{mapbox}");
            assert_eq!(context.get("district"), None, "{mapbox}");
            assert_eq!(
                mapbox["place_formatted"],
                format!("{town}, {country}"),
                "{mapbox}"
            );

            let address = &precisely["address"];
            assert_eq!(address["neighborhood"]["longName"], name, "{precisely}");
            assert_eq!(address["city"]["longName"], town, "{precisely}");
            assert_eq!(address.get("admin2"), None, "{precisely}");
            assert_eq!(
                precisely["location"]["explanation"]["type"], "SUB_TOWN_CENTROID",
                "{precisely}"
            );
        }
    }

    #[tokio::test]
    async fn a_town_point_or_an_area_named_as_its_town_stays_a_town() {
        for (name, alpha3) in [("Gotham", "USA"), ("Trois-Rivières", "CAN")] {
            let [google, here, mapbox, precisely] = asked_of_every_vendor(name, alpha3).await;
            assert_eq!(
                google["types"],
                serde_json::json!(["locality", "political"]),
                "{google}"
            );
            assert_eq!(here["localityType"], "city", "{here}");
            assert_eq!(here["address"]["city"], name, "{here}");
            assert_eq!(mapbox["feature_type"], "place", "{mapbox}");
            assert_eq!(mapbox["context"]["place"]["name"], name, "{mapbox}");
            assert_eq!(
                precisely["location"]["explanation"]["type"], "TOWN_CENTROID",
                "{precisely}"
            );
        }
    }

    #[test]
    fn a_district_that_its_own_answer_lists_above_the_town_is_no_part_of_it() {
        let read = |is_the_district_around_the_town| {
            PlaceInTown::read(
                Layer::District,
                "Providence County",
                Some([-71.8, 41.7, -71.3, 42.0]),
                Some("Providence"),
                is_the_district_around_the_town,
            )
        };
        assert_eq!(read(false), PlaceInTown::Part);
        assert_eq!(read(true), PlaceInTown::NoOtherTown);
        assert_eq!(read(true).shown_layer(Layer::District), Layer::District);
    }

    #[tokio::test]
    async fn a_type_filter_finds_a_part_of_a_town_as_that_part() {
        use crate::http::server::router_tests::state_for;
        let pack = DEFAULTS.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        for (types, found) in [("locality", 1), ("place", 0)] {
            let uri =
                format!("/compat/mapbox/search/geocode/v6/forward?q=Scarborough&types={types}");
            let mapbox = get_json(&router, uri).await;
            let features = mapbox["features"].as_array().expect("features");
            assert_eq!(features.len(), found, "{mapbox}");
        }
        for (types, found) in [("area", 1), ("city", 0)] {
            let uri = format!("/compat/here/v1/geocode?q=Scarborough&types={types}");
            let here = get_json(&router, uri).await;
            let items = here["items"].as_array().expect("items");
            assert_eq!(items.len(), found, "{here}");
        }
    }

    fn write_nested_areas(writer: &mut crate::pack::fixture::PackFixture) {
        use crate::{
            http::test_records::place,
            pack::RecordContext,
            record::{PlaceLayer, PlaceRecord, Record},
        };
        let mut area = |layer,
                        name: &str,
                        alt: &[&str],
                        id: i64,
                        at: [f64; 2],
                        within: &[(PlaceLayer, u64)]| {
            let record = Record::Place(
                layer,
                PlaceRecord {
                    alt_names: alt.iter().map(ToString::to_string).collect(),
                    ..place(id, name, "admin_level:8", at)
                },
            );
            let context = (!within.is_empty()).then(|| RecordContext {
                admin_context: crate::record::context::AdminContextTuple::from_tiers(
                    within.iter().copied(),
                ),
                ..Default::default()
            });
            writer.add(&record, context).expect("area")
        };
        let county = area(
            PlaceLayer::District,
            "Providence County",
            &["Providence"],
            101,
            [-71.5, 41.8],
            &[],
        );
        area(
            PlaceLayer::Locality,
            "Providence",
            &[],
            102,
            [-71.41, 41.82],
            &[(PlaceLayer::District, county)],
        );
        area(
            PlaceLayer::Locality,
            "Köln",
            &["Cologne"],
            103,
            [6.96, 50.94],
            &[],
        );
        area(PlaceLayer::Locality, "Cologne", &[], 104, [10.4, 45.6], &[]);
    }

    #[tokio::test]
    async fn a_default_language_picks_among_alike_names_and_a_plate_code_is_the_county_code() {
        use crate::http::server::router_tests::state_for;
        let pack = DEFAULTS.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let google = get_json(
            &router,
            "/compat/google/v4/geocode/address?addressQuery=1600%20Amphitheatre%20Parkway",
        )
        .await;
        let route = google["results"][0]["addressComponents"]
            .as_array()
            .expect("components")
            .iter()
            .find(|component| component["types"][0] == "route")
            .cloned()
            .expect("a route");
        assert_eq!(route["languageCode"], "en", "{google}");
        let here = get_json(
            &router,
            "/compat/here/v1/geocode?q=1600%20Amphitheatre%20Parkway",
        )
        .await;
        assert_eq!(here["items"][0]["address"]["countyCode"], "SIM", "{here}");
        let paris = get_json(&router, "/compat/here/v1/geocode?q=5%20Rue%20Daunou").await;
        assert_eq!(paris["items"][0]["address"]["county"], "Paris", "{paris}");
        assert_eq!(
            paris["items"][0]["address"].get("countyCode"),
            None,
            "{paris}"
        );
    }

    #[tokio::test]
    async fn a_building_is_the_premise_and_a_door_is_a_door() {
        use crate::http::server::router_tests::state_for;
        let pack = DEFAULTS.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let router = &router;
        let call = |request| async move { send(router, request).await.json() };
        let google = call(get(
            "/compat/google/v4/geocode/address?addressQuery=1600%20Amphitheatre%20Parkway",
        ))
        .await;
        assert_eq!(
            google["results"][0]["types"],
            serde_json::json!(["premise", "street_address"]),
            "{google}"
        );
        let first = &google["results"][0]["addressComponents"][0];
        assert_eq!(
            (
                &first["longText"],
                &first["types"][0],
                &first["languageCode"]
            ),
            (
                &serde_json::json!("Google Building 41"),
                &serde_json::json!("premise"),
                &serde_json::json!("en")
            ),
            "{google}"
        );
        let precisely = |line: &str| {
            let body =
                serde_json::json!({"addresses": [{"addressLines": [line], "country": "USA"}]});
            axum::http::Request::post("/compat/precisely/v1/geocode")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request")
        };
        for (line, description) in [
            ("1600 Amphitheatre Parkway", "BUILDING"),
            ("7 Door Street", "FRONT_DOOR"),
        ] {
            let answer = call(precisely(line)).await;
            assert_eq!(
                answer["responses"][0]["results"][0]["location"]["explanation"]["description"],
                description,
                "{answer}"
            );
        }
    }

    #[tokio::test]
    async fn the_narrowest_of_nested_areas_answers_and_unrelated_ones_stay() {
        use crate::http::server::router_tests::state_for;
        let pack = DEFAULTS.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let titles = |q: &str| {
            let answer = get_json(&router, format!("/compat/here/v1/geocode?q={q}"));
            async move {
                let body = answer.await;
                let mut titles = body["items"]
                    .as_array()
                    .expect("items")
                    .iter()
                    .map(|item| item["title"].as_str().expect("title").to_string())
                    .collect::<Vec<_>>();
                titles.sort();
                titles
            }
        };
        assert_eq!(titles("Providence").await, ["Providence"]);
        assert_eq!(titles("Cologne").await, ["Cologne", "Köln"]);
    }

    #[tokio::test]
    async fn every_vendor_names_a_stated_town_in_the_language_asked() {
        use crate::http::server::router_tests::state_for;
        let pack = STATED_NAMES.join("pack");
        let router = crate::runtime::build_router(state_for(&pack, true), None, None);
        let router = &router;
        let call = |request| async move { send(router, request).await.json() };
        let get = |uri: String| get_json(router, uri);
        for (lang, town, country) in [
            ("fr", "Vienne", "Autriche"),
            ("ru", "Вена", "Австрия"),
            ("de", "Wien", "Österreich"),
        ] {
            let q = "q=42%20Heinestra%C3%9Fe";
            let google = get(format!(
                "/compat/google/v4/geocode/address?addressQuery=42%20Heinestra%C3%9Fe&languageCode={lang}"
            ))
            .await;
            let result = &google["results"][0];
            assert_eq!(result["postalAddress"]["locality"], town, "{google}");
            assert_eq!(
                result["formattedAddress"],
                format!("Heinestraße 42, 1020 {town}, {country}"),
                "{google}"
            );
            let here = get(format!("/compat/here/v1/geocode?{q}&lang={lang}")).await;
            let address = &here["items"][0]["address"];
            assert_eq!(address["city"], town, "{here}");
            assert_eq!(address["countryName"], country, "{here}");
            assert_eq!(
                address["label"],
                format!("Heinestraße 42, 1020 {town}, {country}"),
                "{here}"
            );
            let mapbox = get(format!(
                "/compat/mapbox/search/geocode/v6/forward?{q}&language={lang}"
            ))
            .await;
            let properties = &mapbox["features"][0]["properties"];
            assert_eq!(
                properties["context"]["country"]["name"], country,
                "{mapbox}"
            );
            assert!(
                properties["full_address"]
                    .as_str()
                    .is_some_and(|text| text.contains(town) && !text.contains("Vienna")),
                "{mapbox}"
            );
            let precisely = call(
                axum::http::Request::post("/compat/precisely/v1/geocode")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "preferences": {"maxResults": 1, "clientLocale": lang},
                            "addresses": [{"addressLines": ["42 Heinestraße"], "country": "AT"}],
                        })
                        .to_string(),
                    ))
                    .expect("request"),
            )
            .await;
            let address = &precisely["responses"][0]["results"][0]["address"];
            assert_eq!(address["city"]["longName"], town, "{precisely}");
            assert_eq!(address["country"]["name"], country, "{precisely}");
        }
    }

    #[test]
    fn a_printed_line_keeps_the_stated_town_unless_it_names_an_area_around_the_town() {
        let printed = |stated: &str, context: &crate::api::Context| {
            let address = house("1", "Main Street", stated, "");
            postal_town_of(&address, context).map(str::to_string)
        };
        let montoursville = crate::api::Context {
            sublocality: area("Old Town", None),
            locality: area("Montoursville", None),
            district: area("Lycoming County", None),
            region: area("Pennsylvania", Some("US-PA")),
            ..crate::api::Context::default()
        };
        for (stated, town) in [
            ("Lycoming County", "Montoursville"),
            ("Pennsylvania", "Montoursville"),
            ("MONTOURSVILLE", "Montoursville"),
            ("Old Town", "Old Town"),
            ("Loyalsock Township", "Loyalsock Township"),
        ] {
            assert_eq!(printed(stated, &montoursville).as_deref(), Some(town));
        }
        let nieuwkoop = crate::api::Context {
            sublocality: area("Ter Aar", None),
            locality: area("Nieuwkoop", None),
            ..crate::api::Context::default()
        };
        assert_eq!(printed("Ter Aar", &nieuwkoop).as_deref(), Some("Ter Aar"));
        let townless = crate::api::Context {
            district: area("Lycoming County", None),
            ..crate::api::Context::default()
        };
        assert_eq!(
            printed("Lycoming County", &townless).as_deref(),
            Some("Lycoming County")
        );
    }

    #[test]
    fn only_a_place_area_or_street_id_reaches_the_catalogue() {
        let poi = encode_parts("osm:node:7", Some(Layer::Poi), "Diner, 25 Dorrance Street");
        let address = encode_parts("osm:node:7", Some(Layer::Address), "25 Dorrance Street");
        assert_ne!(poi, address, "one node, two records");
        for id in [&poi, &address] {
            let legacy = id.strip_prefix("og_").expect("og-issued prefix");
            assert_eq!(decode_id(id), decode_id(legacy));
        }
        assert!(matches!(decode_id(&poi), Some(OgRef::Catalogued { .. })));
        assert_eq!(
            decode_id(&address),
            Some(OgRef::Labelled {
                id: "osm:node:7".to_string(),
                layer: Some(Layer::Address),
                label: "25 Dorrance Street".to_string(),
            })
        );
        let forged = URL_SAFE_NO_PAD.encode("osm:node:7\naddress");
        assert_eq!(decode_id(&forged), None);
        let row = encode_parts(
            "openaddresses:us/ri:row:9",
            Some(Layer::Address),
            "1 Main St",
        );
        assert!(matches!(decode_id(&row), Some(OgRef::Labelled { .. })));
        assert_eq!(
            encode_parts("osm:relation:5", Some(Layer::Region), "Rhode Island"),
            encode_parts("osm:relation:5", None, "Rhode Island"),
            "an area's id is the same as answer and as context"
        );
    }
}
