use crate::{
    error::Result,
    record::{Brand, Layer},
    search::{BIAS_RADIUS_M, Request, TextAutocompleteOptions, TextSearchHit, TextSearcher},
    util::fold::search_key,
};

const LEAST_BRANCHES: usize = 2;

struct Chain {
    brand: Brand,
    key: String,
    category: Option<String>,
}

impl Chain {
    fn of(hit: &TextSearchHit) -> Option<Self> {
        let brand = hit.record.brand.clone()?;
        Some(Self {
            key: search_key(&brand.name)?,
            brand,
            category: hit.record.category.clone(),
        })
    }

    fn has(&self, hit: &TextSearchHit) -> bool {
        let is_named = |name: &str| search_key(name).as_ref() == Some(&self.key);
        match &hit.record.brand {
            Some(brand) => match (self.brand.wikidata, brand.wikidata) {
                (Some(own), Some(other)) => own == other,
                _ => is_named(&brand.name),
            },
            None => hit.record.category == self.category && is_named(&hit.record.name),
        }
    }
}

pub(crate) struct Branches<'a> {
    pub(crate) places: &'a TextSearcher,
    pub(crate) options: &'a TextAutocompleteOptions,
    pub(crate) request: &'a Request,
}

impl Branches<'_> {
    pub(crate) fn of(&self, name: &str, limit: usize) -> Result<Vec<TextSearchHit>> {
        let Some(key) = search_key(name) else {
            return Ok(Vec::new());
        };
        let called = self.nearest(name, LEAST_BRANCHES, &mut |hit| {
            Ok(hit.record.brand.is_some()
                && self
                    .names(hit)?
                    .any(|name| search_key(&name).as_ref() == Some(&key)))
        })?;
        let Some(chain) = called.first().and_then(Chain::of) else {
            return Ok(Vec::new());
        };
        if chain.key != key && !called[1..].iter().any(|hit| chain.has(hit)) {
            return Ok(Vec::new());
        }
        let most = limit.max(LEAST_BRANCHES);
        let mut branches = self.nearest(&chain.brand.name, most, &mut |hit| Ok(chain.has(hit)))?;
        if branches.len() < LEAST_BRANCHES {
            branches.clear();
        }
        branches.truncate(limit);
        Ok(branches)
    }

    pub(crate) fn typed_among(
        &self,
        listed: &[TextSearchHit],
        is_typed: impl Fn(&str) -> bool,
    ) -> Result<Option<String>> {
        let mut tried = Vec::<String>::new();
        for hit in listed {
            let Some(name) = self.names(hit)?.find(|name| is_typed(name)) else {
                continue;
            };
            if tried.contains(&name) {
                continue;
            }
            if !self.of(&name, LEAST_BRANCHES)?.is_empty() {
                return Ok(Some(name));
            }
            tried.push(name);
        }
        Ok(None)
    }

    fn names(&self, hit: &TextSearchHit) -> Result<impl Iterator<Item = String>> {
        let brand = hit.record.brand.as_ref().map(|brand| brand.name.clone());
        let is_called_as_its_chain = brand
            .as_deref()
            .is_some_and(|brand| search_key(brand) == search_key(&hit.record.name));
        let others = if is_called_as_its_chain {
            self.places.names(hit)?
        } else {
            Vec::new()
        };
        Ok(brand.into_iter().chain(others))
    }

    fn nearest(
        &self,
        words: &str,
        limit: usize,
        accept: &mut impl FnMut(&TextSearchHit) -> Result<bool>,
    ) -> Result<Vec<TextSearchHit>> {
        let Some(focus) = self.options.focus else {
            return Ok(Vec::new());
        };
        self.places.nearest_holding(
            words,
            (focus, BIAS_RADIUS_M),
            limit,
            (&self.options.countries, self.options.bbox),
            self.request,
            &mut |hit| Ok(hit.record.layer == Layer::Poi.as_str() && accept(hit)?),
        )
    }
}
