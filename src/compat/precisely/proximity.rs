use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Request, State},
};
use serde::{Deserialize, Serialize};

use super::{
    BODY_NOT_VALID, DistanceUnit, Failure, INVALID_REQUEST, MAX_RESULTS_MESSAGE, country_code,
    found_status, given, invalid_request, read_json,
    result::{self, Feature, Product},
};
use crate::compat::{Args, VendorError};
use crate::http::server::{self, AppState};

#[derive(Debug, Deserialize)]
struct ProximityRequest {
    preferences: Option<ProximityPreferences>,
    location: Option<ProximityLocation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProximityPreferences {
    dataset: Option<String>,
    max_results: Option<i64>,
    distance: Option<Distance>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Distance {
    value: Option<f64>,
    distance_unit: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProximityLocation {
    address_id: Option<String>,
    longitude: Option<f64>,
    latitude: Option<f64>,
    country: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ProximityResponse {
    response: ResponseBody,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ResponseBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    address_id: Option<String>,
    status: &'static str,
    results: Vec<ProximityResult>,
}

#[derive(Debug, Serialize)]
struct ProximityResult {
    distance: f64,
    location: Point,
    metadata: BTreeMap<&'static str, String>,
}

#[derive(Debug, Serialize)]
struct Point {
    latitude: f64,
    longitude: f64,
}

fn metres_per(unit: &str) -> Option<f64> {
    let unit = match unit.to_ascii_uppercase().as_str() {
        "METER" => DistanceUnit::Meter,
        "KILOMETER" => DistanceUnit::Kilometer,
        "FOOT" => DistanceUnit::Foot,
        "MILE" => DistanceUnit::Mile,
        _ => return None,
    };
    Some(unit.metres())
}

const DATASETS: [&str; 2] = ["osm", "openaddresses"];

const DEFAULT_UNIT: &str = "KILOMETER";

pub(super) async fn proximity_search(
    State(state): State<AppState>,
    request: Request,
) -> Result<Json<ProximityResponse>, VendorError> {
    let body = read_json::<ProximityRequest>(&state, request, INVALID_REQUEST).await?;
    let not_valid = || invalid_request(BODY_NOT_VALID);
    let (Some(preferences), Some(location)) = (body.preferences, body.location) else {
        return Err(not_valid());
    };
    let Some(dataset) = given(preferences.dataset.as_deref()) else {
        return Err(invalid_request(
            "Dataset is not provided in the request (DIS-LI-1031)",
        ));
    };
    let dataset = dataset.to_ascii_lowercase();
    if !DATASETS.contains(&dataset.as_str()) {
        return Err(invalid_request(format!(
            "Dataset {dataset} is not held by this server, which searches the osm and \
             openaddresses addresses of its Pack (DIS-LI-1031)"
        )));
    }
    let max_results = preferences.max_results.unwrap_or(1);
    if !usize::try_from(max_results)
        .is_ok_and(|max| (1..=crate::http::bounds::MAX_SEARCH_LIMIT).contains(&max))
    {
        return Err(invalid_request(MAX_RESULTS_MESSAGE));
    }
    let country = given(location.country.as_deref())
        .ok_or_else(|| invalid_request("Country is not provided in the request (DIS-LI-1015)"))?;
    let (Some(lon), Some(lat)) = (location.longitude, location.latitude) else {
        return Err(not_valid());
    };
    let unit = preferences
        .distance
        .as_ref()
        .and_then(|distance| given(distance.distance_unit.as_deref()))
        .unwrap_or(DEFAULT_UNIT);
    let metres = metres_per(unit).ok_or_else(not_valid)?;
    let radius = preferences
        .distance
        .and_then(|distance| distance.value)
        .map(|value| value * metres);

    let args = Args::new()
        .set("lon", lon.to_string())
        .set("lat", lat.to_string())
        .set("layer", "address")
        .set("limit", max_results.to_string())
        .maybe("radius", radius.map(crate::compat::radius));
    let country_asked = country_code(country);
    let collection = server::reverse_addresses_where(&state, args.query(), move |state, id| {
        let pack = state.pack();
        let record = pack.record_summary(id)?;
        let source = &record.source.dataset;
        if source != &dataset
            && !source
                .strip_prefix(&dataset)
                .is_some_and(|tail| tail.starts_with(':'))
        {
            return Ok(false);
        }
        let wanted = |code: &str| code.eq_ignore_ascii_case(&country_asked);
        let context_country = pack
            .boundary_context(id)?
            .and_then(|context| {
                context
                    .admin_context
                    .get(crate::record::PlaceLayer::Country)
            })
            .and_then(|country| pack.country_code(country));
        Ok(context_country.map_or_else(
            || {
                record
                    .address
                    .country
                    .as_deref()
                    .is_some_and(|code| wanted(&country_code(code)))
            },
            |code| wanted(code.as_str()),
        ) || pack
            .territories(id, &pack.enclosing_areas(id)?)
            .any(|code| wanted(code.as_str())))
    })
    .await
    .map_err(|problem| Failure::of(&problem, Some(country)).into_error(problem))?;
    let features = collection
        .features
        .iter()
        .map(Feature::from)
        .collect::<Vec<_>>();
    let results = features
        .iter()
        .filter_map(|feature| {
            let candidate = feature.candidate(Product::Geocode);
            let address = &candidate.address;
            let distance_m = feature.distance_m()?;
            if radius.is_some_and(|radius| distance_m > radius) {
                return None;
            }
            let name = |field: &Option<result::AdminField>| {
                field.as_ref().and_then(|field| field.long_name.clone())
            };
            let metadata = [
                (
                    "PBKEY",
                    candidate.custom_fields.get(result::ID_FIELD).cloned(),
                ),
                ("FORMATTEDADDRESS", address.formatted_address.clone()),
                ("ADDRLINE1", address.formatted_street_address.clone()),
                ("ADDNUMBER", address.address_number.clone()),
                ("STREETNAME", address.street.clone()),
                ("CITY", name(&address.city)),
                ("ADMIN2", name(&address.admin2)),
                (
                    "ADMIN1",
                    address.admin1.as_ref().and_then(|admin1| {
                        admin1
                            .short_name
                            .clone()
                            .or_else(|| admin1.long_name.clone())
                    }),
                ),
                ("POSTALCODE", address.postal_code.clone()),
                ("POSTALCODEEXT", address.postal_code_ext.clone()),
                (
                    "COUNTRY",
                    address
                        .country
                        .as_ref()
                        .and_then(|country| country.iso_alpha3_code)
                        .map(str::to_string),
                ),
            ]
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?)))
            .collect();
            let [longitude, latitude] = feature.coordinates();
            Some(ProximityResult {
                distance: distance_m / metres,
                location: Point {
                    latitude,
                    longitude,
                },
                metadata,
            })
        })
        .collect::<Vec<_>>();
    Ok(Json(ProximityResponse {
        response: ResponseBody {
            address_id: location.address_id,
            status: found_status(&results),
            results,
        },
    }))
}
