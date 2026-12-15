use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::answer::Format;

#[derive(Debug, Deserialize)]
pub(crate) struct Engine {
    pub port: u16,
    reverse: String,
}

impl Engine {
    pub(crate) fn load(format: Format) -> Result<Self> {
        let mut endpoints: BTreeMap<Format, Engine> =
            serde_json::from_str(include_str!("../../endpoints.json"))?;
        endpoints
            .remove(&format)
            .context("missing reverse endpoint")
    }

    pub(crate) fn url(&self, lat: f64, lon: f64) -> String {
        let path = self
            .reverse
            .replace("{lat}", &lat.to_string())
            .replace("{lon}", &lon.to_string());
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

pub(crate) fn get_json(http: &ureq::Agent, url: &str) -> Result<(u16, Option<Value>)> {
    let mut resp = http.get(url).call()?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string()?;
    let features = serde_json::from_str::<Value>(&body).ok().filter(|v| {
        v.get("features")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items
                    .iter()
                    .all(|item| item.get("properties").is_some_and(Value::is_object))
            })
    });
    Ok((status, features))
}
