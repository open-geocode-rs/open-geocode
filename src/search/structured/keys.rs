use std::sync::Arc;

use tantivy::{DocId, Index, columnar::StrColumn};

use super::{AREA_CELLS, Keyed, box_cells, cell};
use crate::{
    error::Result,
    pack,
    parse::lattice::{Tokens, dictionary::Dictionaries},
    record::{AddressComponents, Layer, Record},
    search::{
        STREET_CELLS, SegmentColumns, expand_street_words, extent_middle, judging::RecordAreas,
        street_keys_of, structured_layer,
    },
    util::{fold::search_key, street_words::expand_final_direction},
};

struct Segment {
    id: String,
    columns: SegmentColumns,
    base: DocId,
    end: DocId,
}

pub(crate) struct KeySource {
    pack: Arc<pack::Reader>,
    dictionaries: Dictionaries,
    segments: Vec<Segment>,
}

impl KeySource {
    pub(crate) fn open(pack: Arc<pack::Reader>, index: &Index) -> Result<Self> {
        let mut segments = Vec::new();
        let mut base = 0;
        for segment in index.reader()?.searcher().segment_readers() {
            let end = base + segment.max_doc();
            segments.push(Segment {
                id: segment.segment_id().uuid_string(),
                columns: SegmentColumns::read(segment)?,
                base,
                end,
            });
            base = end;
        }
        Ok(Self {
            dictionaries: Dictionaries::open(pack.container())?,
            pack,
            segments,
        })
    }

    pub(super) fn segments(&self) -> Vec<(String, u32)> {
        self.segments
            .iter()
            .map(|segment| (segment.id.clone(), segment.end - segment.base))
            .collect()
    }

    pub(super) fn area_names(&self) -> Vec<(String, Vec<u32>)> {
        self.dictionaries.area_lists()
    }

    fn street_keys(&self, words: &[String]) -> Vec<String> {
        street_keys_of(words, &|word| self.dictionaries.describes_street(word))
    }

    pub(crate) fn keys(&self, doc: DocId) -> Result<Keyed> {
        let mut keyed = Keyed::default();
        let Some(segment) = self.segments.iter().find(|segment| doc < segment.end) else {
            return Ok(keyed);
        };
        let (columns, doc) = (&segment.columns, doc - segment.base);
        let Some(record_id) = columns.record_id.first(doc) else {
            return Ok(keyed);
        };
        let records = self.pack.records();
        let header_layer = records.header(record_id)?.layer;
        if header_layer == Layer::Country || records.is_parcel(record_id)? {
            return Ok(keyed);
        }
        let layer = structured_layer(header_layer);
        let first = |column: &Option<StrColumn>| -> Result<String> {
            let mut text = String::new();
            if let Some(column) = column
                && let Some(ord) = column.term_ords(doc).next()
            {
                column.ord_to_str(ord, &mut text)?;
            }
            Ok(text)
        };
        let countries = first(&columns.country_code)?;
        keyed.countries = countries.split(' ').map(String::from).collect();
        let extent = columns.extent.extent(doc);
        let record = records.record(record_id)?;
        if matches!(&record, Record::Poi(poi) if poi.source.gers().is_some()) {
            return Ok(Keyed::default());
        }
        let postcode_keys = |postcode: &str, names: &mut Vec<String>| {
            let Some(key) = search_key(postcode) else {
                return;
            };
            names.push(key.split_whitespace().collect());
            if key.contains(' ') {
                names.extend(key.split_whitespace().next().map(str::to_string));
            }
        };
        if layer == 0 {
            let Some([west, south, east, north]) = extent else {
                return Ok(keyed);
            };
            keyed.cells = box_cells([west, south, east, north], AREA_CELLS).unwrap_or_else(|| {
                let mut corners = vec![
                    cell(west, south),
                    cell(east, south),
                    cell(west, north),
                    cell(east, north),
                ];
                corners.sort_unstable();
                corners.dedup();
                corners
            });
            match &record {
                Record::Postcode(postcode) => postcode_keys(&postcode.postcode, &mut keyed.names),
                _ => keyed
                    .names
                    .extend(record.names().into_iter().filter_map(search_key)),
            }
            keyed.areas.extend(u32::try_from(record_id).ok());
            keyed.names.sort_unstable();
            keyed.names.dedup();
            return Ok(keyed);
        }
        let (names, postcode): (Vec<&str>, Option<&str>) = match &record {
            Record::Address(address) => (
                address.address.subject().into_iter().collect(),
                address.address.postcode.as_deref(),
            ),
            Record::Poi(poi) => (
                poi.address
                    .as_ref()
                    .and_then(AddressComponents::subject)
                    .into_iter()
                    .collect(),
                poi.address
                    .as_ref()
                    .and_then(|address| address.postcode.as_deref()),
            ),
            Record::Interpolation(interpolation) => (
                interpolation
                    .address
                    .street
                    .as_deref()
                    .or(interpolation.address.place.as_deref())
                    .into_iter()
                    .collect(),
                interpolation.address.postcode.as_deref(),
            ),
            Record::Street(street) => (
                std::iter::once(&street.name)
                    .chain(&street.alt_names)
                    .map(String::as_str)
                    .collect(),
                None,
            ),
            _ => (Vec::new(), None),
        };
        for name in names {
            let mut words = expand_street_words(&Tokens::new(name).words);
            expand_final_direction(&mut words);
            let keys = self.street_keys(&words);
            keyed.second_keys += u64::from(keys.len() > 1);
            if let Some(canonical) = keys.last()
                && !keyed.canonical.contains(canonical)
            {
                keyed.canonical.push(canonical.clone());
            }
            for key in keys {
                if !keyed.streets.contains(&key) {
                    keyed.streets.push(key);
                }
            }
        }
        if keyed.streets.is_empty() {
            return Ok(keyed);
        }
        let [lon, lat] = extent.map_or([0, 0], extent_middle);
        keyed.cell = cell(lon, lat);
        if (lon, lat) == (0, 0) {
            return Ok(keyed);
        }
        keyed.cells = match (header_layer, extent) {
            (Layer::Street, Some(extent)) => {
                box_cells(extent, STREET_CELLS).unwrap_or_else(|| vec![cell(lon, lat)])
            }
            _ => vec![cell(lon, lat)],
        };
        let areas = RecordAreas::of(&self.pack, record_id, &record)?;
        keyed.names.extend(areas.localities);
        keyed.names.extend(areas.regions);
        if let Some(postcode) = postcode {
            postcode_keys(postcode, &mut keyed.names);
        }
        keyed.names.sort_unstable();
        keyed.names.dedup();
        keyed.names.retain(|name| !name.is_empty());
        keyed.areas = areas
            .chain
            .iter()
            .filter_map(|id| u32::try_from(*id).ok())
            .collect();
        Ok(keyed)
    }
}
