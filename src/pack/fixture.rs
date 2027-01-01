use std::{
    ops::{Deref, DerefMut},
    path::Path,
    sync::Arc,
};

use super::{
    BuildStats, InGeneration, Manifest, Reader, RecordContext, RowIndex, SealedPack, Writer,
};
use crate::{
    memory::MemoryBudget,
    pack::lookup_tables::SectionBuild,
    record::{PlaceLayer, PlaceRecord, Record, context::AdminContextTuple},
};

pub(crate) struct PackFixture(Option<InGeneration<Writer>>);

impl PackFixture {
    pub(crate) fn create(path: impl AsRef<Path>) -> crate::Result<Self> {
        Writer::create(path).map(|writer| Self(Some(writer)))
    }

    pub(crate) fn add(
        &mut self,
        record: &Record,
        context: Option<RecordContext>,
    ) -> crate::Result<RowIndex> {
        let context = context.map(|mut context| {
            if context.enclosing.is_empty() {
                let named = context.admin_context.entries().iter().rev();
                context.enclosing = named.map(|area| area.record_id).collect();
                context.enclosing.dedup();
            }
            context
        });
        let writer = self.0.take().expect("a fixture has an open Pack writer");
        let (writer, row) = writer.write(record, context)?;
        self.0 = Some(writer);
        Ok(row)
    }

    pub(crate) fn add_area(
        &mut self,
        tier: PlaceLayer,
        place: PlaceRecord,
        areas: &mut Vec<(PlaceLayer, RowIndex)>,
    ) -> crate::Result<RowIndex> {
        let around = areas.iter().copied().filter(|(wider, _)| *wider < tier);
        let context = RecordContext {
            admin_context: AdminContextTuple::from_tiers(around),
            ..RecordContext::default()
        };
        let row = self.add(&Record::Place(tier, place), Some(context))?;
        areas.push((tier, row));
        Ok(row)
    }

    pub(crate) fn name_area(&mut self, row: RowIndex, area: &PlaceRecord) {
        let names = std::iter::once(&area.name).chain(&area.alt_names);
        Arc::make_mut(&mut self.context_names).insert(row, names.cloned().collect());
    }

    pub(crate) fn seal(self) -> crate::Result<(InGeneration<SealedPack>, BuildStats)> {
        self.0.expect("a fixture has an open Pack writer").seal()
    }

    pub(crate) fn seal_with_streets_and_ids(self) -> InGeneration<SealedPack> {
        let scratch = Arc::clone(self.scratch());
        let (mut sealed, _) = self.seal().expect("seal");
        let pack = Arc::new(Reader::open(sealed.path()).expect("sealed Pack"));
        let section_build = SectionBuild {
            scratch: &scratch,
            memory: &MemoryBudget::unlimited(),
            sorter_bytes: usize::MAX,
            check_cancelled: &|| Ok(()),
        };
        let index = crate::pack::text_index::open_text_index(pack.container()).expect("text index");
        let files = sealed.generation().join("structured");
        let mut sections =
            crate::search::structured::sections(&pack, &index, &files, &section_build)
                .expect("street index");
        sections.push(super::ids::section(&pack, &section_build).expect("ids"));
        drop((index, pack));
        sealed.add_sections(sections).expect("sections");
        sealed
    }

    pub(crate) fn finish(self) -> crate::Result<Manifest> {
        self.0.expect("a fixture has an open Pack writer").finish()
    }
}

impl Deref for PackFixture {
    type Target = Writer;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_deref()
            .expect("a fixture has an open Pack writer")
    }
}

impl DerefMut for PackFixture {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
            .as_deref_mut()
            .expect("a fixture has an open Pack writer")
    }
}
