use serde::{Deserialize, Serialize};

use super::{PlaceLayer, RecordId};

pub const CONTEXT_FLAG_AMBIGUOUS_ADMIN: u16 = 1;
pub(crate) const CONTEXT_FLAG_OUTER_ONLY: u16 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TierSet(u16);

impl TierSet {
    pub fn of(tier: PlaceLayer) -> Self {
        Self(1 << tier as u16)
    }

    pub fn contains(self, tier: PlaceLayer) -> bool {
        self.0 & Self::of(tier).0 != 0
    }

    pub fn insert(&mut self, tier: PlaceLayer) {
        self.0 |= Self::of(tier).0;
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = PlaceLayer> {
        PlaceLayer::ALL
            .into_iter()
            .filter(move |tier| self.contains(*tier))
    }

    pub fn outermost(self) -> Option<PlaceLayer> {
        self.iter().next()
    }

    pub(crate) fn from_bits(bits: u16) -> Option<Self> {
        let known = PlaceLayer::ALL
            .into_iter()
            .fold(0, |known, tier| known | Self::of(tier).0);
        (bits & !known == 0).then_some(Self(bits))
    }

    pub(crate) fn bits(self) -> u16 {
        self.0
    }
}

impl FromIterator<PlaceLayer> for TierSet {
    fn from_iter<I: IntoIterator<Item = PlaceLayer>>(tiers: I) -> Self {
        let mut set = Self::default();
        for tier in tiers {
            set.insert(tier);
        }
        set
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AdminEntry {
    pub record_id: RecordId,
    pub tiers: TierSet,
}

impl AdminEntry {
    fn rank(&self) -> Option<PlaceLayer> {
        self.tiers.outermost()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AdminContextTuple {
    entries: Vec<AdminEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordContext {
    pub admin_context: AdminContextTuple,
    pub flags: u16,
    pub enclosing: Vec<RecordId>,
    pub zone: Option<u16>,
}

impl RecordContext {
    pub fn holds_nothing_to_store(&self) -> bool {
        self.admin_context.is_empty() && self.enclosing.is_empty() && self.zone.is_none()
    }

    pub fn is_area_list(&self) -> bool {
        self.flags & CONTEXT_FLAG_OUTER_ONLY != 0
            || (self.admin_context.is_empty() && !self.enclosing.is_empty())
    }
}

impl AdminContextTuple {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[AdminEntry] {
        &self.entries
    }

    pub fn set(&mut self, tier: PlaceLayer, record_id: RecordId) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.record_id == record_id)
        {
            entry.tiers.insert(tier);
            self.sort();
            return;
        }
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.tiers.contains(tier))
        {
            entry.record_id = record_id;
            self.sort();
        } else {
            let entry = AdminEntry {
                record_id,
                tiers: TierSet::of(tier),
            };
            let at = self
                .entries
                .partition_point(|held| held.rank() < entry.rank());
            self.entries.insert(at, entry);
        }
    }

    fn sort(&mut self) {
        self.entries.sort_by_key(AdminEntry::rank);
    }

    pub fn get(&self, tier: PlaceLayer) -> Option<RecordId> {
        self.entries
            .iter()
            .find(|entry| entry.tiers.contains(tier))
            .map(|entry| entry.record_id)
    }

    pub fn get_or_finer(&self, tier: PlaceLayer) -> Option<RecordId> {
        let group = tier.record_layer();
        self.entries
            .iter()
            .find(|entry| {
                entry
                    .tiers
                    .iter()
                    .any(|at| at >= tier && at.record_layer() == group)
            })
            .map(|entry| entry.record_id)
    }

    pub fn parent_record_ids(&self) -> impl Iterator<Item = RecordId> + '_ {
        self.entries.iter().rev().map(|entry| entry.record_id)
    }

    #[must_use]
    pub fn above(&self, tier: PlaceLayer) -> Self {
        Self {
            entries: self
                .entries
                .iter()
                .filter(|entry| entry.tiers.iter().all(|held| held < tier))
                .copied()
                .collect(),
        }
    }

    pub fn retain(&mut self, keep: impl FnMut(&AdminEntry) -> bool) {
        self.entries.retain(keep);
    }

    pub fn country_record_id(&self) -> Option<RecordId> {
        self.get(PlaceLayer::Country)
    }

    pub fn region_record_id(&self) -> Option<RecordId> {
        self.get(PlaceLayer::Region)
    }

    pub fn district_record_id(&self) -> Option<RecordId> {
        self.get(PlaceLayer::District)
    }

    pub fn locality_record_id(&self) -> Option<RecordId> {
        self.get(PlaceLayer::Locality)
    }

    pub fn neighbourhood_record_id(&self) -> Option<RecordId> {
        self.get(PlaceLayer::Neighbourhood)
    }

    pub fn place_record_id(&self) -> Option<RecordId> {
        self.get(PlaceLayer::Place)
    }
}

impl AdminContextTuple {
    pub fn from_tiers<I>(tiers: I) -> Self
    where
        I: IntoIterator<Item = (PlaceLayer, RecordId)>,
    {
        let mut chain = Self::default();
        for (tier, record_id) in tiers {
            chain.set(tier, record_id);
        }
        chain
    }
}

impl FromIterator<AdminEntry> for AdminContextTuple {
    fn from_iter<I: IntoIterator<Item = AdminEntry>>(entries: I) -> Self {
        let mut chain = Self::default();
        for entry in entries {
            if entry.tiers.is_empty() {
                continue;
            }
            match chain
                .entries
                .iter_mut()
                .find(|held| held.record_id == entry.record_id)
            {
                Some(held) => {
                    for tier in entry.tiers.iter() {
                        held.tiers.insert(tier);
                    }
                }
                None => chain.entries.push(entry),
            }
        }
        chain.sort();
        chain
    }
}
