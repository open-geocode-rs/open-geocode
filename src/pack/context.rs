use std::collections::{BTreeMap, HashMap};

use crate::error::{Error, Result};

use crate::{
    container::{Bytes, Container, Writer},
    pack::{
        enclosing::{self, AreaTags},
        records::ContextRef,
    },
    record::{
        RowIndex,
        chain::TownBasis,
        context::{AdminContextTuple, AdminEntry, RecordContext, TierSet},
    },
    util::codec::{read_u32_le, read_u64_le},
};

pub const SECTION_TUPLES: &str = "context/tuples";
pub const CONTEXT_VERSION: u32 = 5;
const ENTRY_BYTES: usize = 6;
const CHAIN_HEADER_BYTES: usize = 4;
const MAX_CHAIN: usize = 32;

type ChainKey = (
    AdminContextTuple,
    Option<TownBasis>,
    Vec<RowIndex>,
    Option<u16>,
);

#[derive(Debug, Default)]
pub struct TupleWriter {
    tuples: Vec<(AdminContextTuple, Option<TownBasis>, Option<u16>)>,
    lists: Vec<Vec<RowIndex>>,
    ids: HashMap<ChainKey, u32>,
    area_tags: BTreeMap<RowIndex, AreaTags>,
}

impl TupleWriter {
    pub fn set_area_tags(&mut self, tags: BTreeMap<RowIndex, AreaTags>) {
        self.area_tags = tags;
    }

    pub fn intern(&mut self, context: &RecordContext) -> Result<Option<ContextRef>> {
        if context.holds_nothing_to_store() {
            return Ok(None);
        }
        if context.zone == Some(u16::MAX) {
            return Err(Error::Inconsistent(
                "a timezone's index is past what a chain stores".into(),
            ));
        }
        let key = (
            context.admin_context.clone(),
            context.town,
            context.enclosing.clone(),
            context.zone,
        );
        let tuple_id = if let Some(id) = self.ids.get(&key) {
            *id
        } else {
            for entry in context.admin_context.entries() {
                if entry.record_id >= u64::from(u32::MAX) {
                    return Err(Error::IdOutOfRange {
                        what: "context record",
                        id: entry.record_id,
                    });
                }
            }
            if context.admin_context.entries().len() > MAX_CHAIN {
                return Err(Error::Inconsistent(
                    "context chain is longer than the format allows".into(),
                ));
            }
            let id = u32::try_from(self.tuples.len())
                .map_err(|_| Error::Inconsistent("context table is full".into()))?;
            self.tuples.push((key.0.clone(), key.1, key.3));
            self.lists.push(key.2.clone());
            self.ids.insert(key, id);
            id
        };
        Ok(Some(ContextRef { tuple_id }))
    }

    pub fn tuple_count(&self) -> u64 {
        self.tuples.len() as u64
    }

    pub fn finish(self, pack: &mut Writer) -> Result<Vec<AdminContextTuple>> {
        let mut bytes =
            Vec::with_capacity(8 + self.tuples.len() * (CHAIN_HEADER_BYTES + 4 * ENTRY_BYTES));
        bytes.extend_from_slice(&(self.tuples.len() as u64).to_le_bytes());
        for (tuple, town, zone) in &self.tuples {
            bytes.push(tuple.entries().len() as u8);
            bytes.push(town.map_or(0, |town| town.to_byte() + 1));
            bytes.extend_from_slice(&zone.map_or(0, |zone| zone + 1).to_le_bytes());
            for entry in tuple.entries() {
                bytes.extend_from_slice(&(entry.record_id as u32).to_le_bytes());
                bytes.extend_from_slice(&entry.tiers.bits().to_le_bytes());
            }
        }
        pack.add(SECTION_TUPLES, CONTEXT_VERSION, &bytes)?;
        enclosing::write(pack, &self.lists, &self.area_tags)?;
        Ok(self.tuples.into_iter().map(|(tuple, ..)| tuple).collect())
    }
}

#[derive(Debug, Clone)]
pub struct Reader {
    tuples: Bytes,
    offsets: Vec<u32>,
}

impl Reader {
    pub fn open(container: &Container) -> Result<Self> {
        let tuples = container.section(SECTION_TUPLES, CONTEXT_VERSION)?;
        let truncated = || Error::Inconsistent("context table is truncated".into());
        let count = read_u64_le(&tuples, 0).ok_or_else(truncated)?;
        let mut offsets = Vec::with_capacity(count as usize);
        let mut offset = 8usize;
        for _ in 0..count {
            let len = *tuples.get(offset).ok_or_else(truncated)? as usize;
            if len > MAX_CHAIN {
                return Err(Error::Inconsistent("context chain is too long".into()));
            }
            offsets.push(
                u32::try_from(offset)
                    .map_err(|_| Error::Inconsistent("context table is too large".into()))?,
            );
            offset = offset
                .checked_add(CHAIN_HEADER_BYTES + len * ENTRY_BYTES)
                .ok_or_else(truncated)?;
            if offset > tuples.len() {
                return Err(truncated());
            }
        }
        if offset != tuples.len() {
            return Err(Error::Inconsistent(
                "context table does not match its chain count".into(),
            ));
        }
        Ok(Self { tuples, offsets })
    }

    pub fn resolve(&self, reference: ContextRef) -> Result<RecordContext> {
        let Some(&offset) = self.offsets.get(reference.tuple_id as usize) else {
            return Err(Error::IdOutOfRange {
                what: "context tuple",
                id: u64::from(reference.tuple_id),
            });
        };
        let offset = offset as usize;
        let len = self.tuples[offset] as usize;
        let town = match self.tuples[offset + 1].checked_sub(1) {
            Some(byte) => Some(TownBasis::from_byte(byte).ok_or_else(|| {
                Error::Inconsistent("a chain's town has an unknown source".into())
            })?),
            None => None,
        };
        let zone = u16::from_le_bytes([self.tuples[offset + 2], self.tuples[offset + 3]]);
        let mut entries = Vec::with_capacity(len);
        for index in 0..len {
            let at = offset + CHAIN_HEADER_BYTES + index * ENTRY_BYTES;
            let record_id = read_u32_le(&self.tuples, at).expect("validated table");
            let bits = u16::from_le_bytes([self.tuples[at + 4], self.tuples[at + 5]]);
            let tiers = TierSet::from_bits(bits)
                .ok_or_else(|| Error::Inconsistent("unknown context tier".into()))?;
            entries.push(AdminEntry {
                record_id: RowIndex::from(record_id),
                tiers,
            });
        }
        Ok(RecordContext {
            admin_context: entries.into_iter().collect(),
            town,
            outer_only: false,
            enclosing: Vec::new(),
            zone: zone.checked_sub(1),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::PlaceLayer;
    use crate::test_support::TempDir;

    #[test]
    fn every_tier_round_trips_through_its_bit() {
        for tier in PlaceLayer::ALL {
            let set = TierSet::of(tier);
            assert_eq!(TierSet::from_bits(set.bits()), Some(set), "{tier:?}");
            assert!(set.contains(tier));
            assert_eq!(set.outermost(), Some(tier));
        }
        let all = PlaceLayer::ALL.into_iter().collect::<TierSet>();
        assert_eq!(all.iter().count(), PlaceLayer::ALL.len(), "every tier");
        assert_eq!(
            all.outermost(),
            Some(PlaceLayer::Country),
            "outermost first"
        );
        assert_eq!(
            TierSet::from_bits(1 << PlaceLayer::ALL.len()),
            None,
            "unknown bit"
        );
        assert_eq!(TierSet::from_bits(u16::MAX), None);
    }

    #[test]
    fn an_area_can_be_two_tiers_at_once() {
        let chain = AdminContextTuple::from_tiers([
            (PlaceLayer::Country, 1),
            (PlaceLayer::Region, 2),
            (PlaceLayer::Locality, 2),
        ]);

        assert_eq!(chain.get(PlaceLayer::Region), Some(2), "Berlin the state");
        assert_eq!(chain.get(PlaceLayer::Locality), Some(2), "Berlin the city");
        assert_eq!(chain.entries().len(), 2, "one entry, not two: {chain:?}");
        let berlin = chain.entries()[1];
        assert_eq!(
            berlin.tiers.iter().collect::<Vec<_>>(),
            [PlaceLayer::Region, PlaceLayer::Locality]
        );
    }

    #[test]
    fn a_chain_keeps_the_zone_it_is_given_and_a_zone_alone_is_a_chain() {
        let dir = TempDir::new("context");
        let path = dir.join("pack");
        let town = AdminContextTuple::from_tiers([(PlaceLayer::Locality, 3)]);
        let context = |admin_context: &AdminContextTuple, zone| RecordContext {
            admin_context: admin_context.clone(),
            outer_only: false,
            zone,
            ..RecordContext::default()
        };
        let mut writer = TupleWriter::default();
        let mut intern = |context: &RecordContext| {
            writer
                .intern(context)
                .expect("intern")
                .map(|reference| reference.tuple_id)
        };
        let nowhere = AdminContextTuple::default();
        assert_eq!(intern(&context(&town, None)), Some(0));
        assert_eq!(intern(&context(&town, Some(0))), Some(1));
        assert_eq!(intern(&context(&town, Some(418))), Some(2));
        assert_eq!(intern(&context(&town, Some(0))), Some(1));
        assert_eq!(intern(&context(&nowhere, Some(7))), Some(3));
        assert_eq!(intern(&context(&nowhere, None)), None);
        assert_eq!(
            writer
                .intern(&context(&town, Some(u16::MAX)))
                .expect_err("past the format")
                .to_string(),
            Error::Inconsistent("a timezone's index is past what a chain stores".into())
                .to_string()
        );
        assert_eq!(writer.tuple_count(), 4);

        let mut pack = Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("finish");
        pack.finish().expect("pack finish");
        let reader = Reader::open(&Container::open(&path).expect("open")).expect("reader");
        let resolve = |tuple_id| reader.resolve(ContextRef { tuple_id }).expect("resolve");
        assert_eq!(resolve(0), context(&town, None));
        assert_eq!(resolve(1), context(&town, Some(0)));
        assert_eq!(resolve(2), context(&town, Some(418)));
        assert_eq!(resolve(3), context(&nowhere, Some(7)));
    }

    #[test]
    fn a_mark_alone_is_no_chain_and_an_area_list_alone_is_one() {
        let marked = RecordContext {
            outer_only: true,
            ..Default::default()
        };
        let areas = RecordContext {
            enclosing: vec![5, 9],
            ..Default::default()
        };
        let mut writer = TupleWriter::default();
        assert_eq!(writer.intern(&marked).expect("mark"), None);
        assert_eq!(
            writer.intern(&areas).expect("areas"),
            Some(ContextRef { tuple_id: 0 })
        );
        assert_eq!(writer.tuple_count(), 1);
    }

    #[test]
    fn interns_tuples_and_resolves_references() {
        let dir = TempDir::new("context");
        let path = dir.join("pack");
        let tuple = AdminContextTuple::from_tiers([
            (PlaceLayer::Country, 1),
            (PlaceLayer::Region, 2),
            (PlaceLayer::Locality, 3),
        ]);
        let mut writer = TupleWriter::default();
        let first = writer
            .intern(&RecordContext {
                admin_context: tuple.clone(),
                outer_only: false,
                ..Default::default()
            })
            .expect("intern")
            .expect("reference");
        let second = writer
            .intern(&RecordContext {
                admin_context: tuple.clone(),
                outer_only: true,
                ..Default::default()
            })
            .expect("intern")
            .expect("reference");
        assert_eq!(first.tuple_id, second.tuple_id);
        assert_eq!(
            writer.intern(&RecordContext::default()).expect("empty"),
            None
        );
        assert_eq!(writer.tuple_count(), 1);

        let mut pack = Writer::create(&path).expect("pack");
        writer.finish(&mut pack).expect("finish");
        pack.finish().expect("pack finish");
        let reader = Reader::open(&Container::open(&path).expect("open")).expect("reader");
        let resolved = reader.resolve(second).expect("resolve");
        assert_eq!(resolved.admin_context, tuple);
        assert_eq!(
            resolved
                .admin_context
                .parent_record_ids()
                .collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
    }
}
