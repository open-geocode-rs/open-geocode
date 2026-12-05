use std::{
    ops::{Deref, DerefMut},
    path::Path,
};

use super::{BuildStats, InGeneration, Manifest, RecordContext, RecordId, SealedPack, Writer};

pub(crate) struct PackFixture(Option<InGeneration<Writer>>);

impl PackFixture {
    pub(crate) fn create(path: impl AsRef<Path>) -> crate::Result<Self> {
        Writer::create(path).map(|writer| Self(Some(writer)))
    }

    pub(crate) fn add(
        &mut self,
        record: &crate::record::Record,
        context: Option<RecordContext>,
    ) -> crate::Result<RecordId> {
        let writer = self.0.take().expect("a fixture has an open Pack writer");
        let (writer, row) = writer.write(record, context)?;
        self.0 = Some(writer);
        Ok(row)
    }

    pub(crate) fn seal(self) -> crate::Result<(InGeneration<SealedPack>, BuildStats)> {
        self.0.expect("a fixture has an open Pack writer").seal()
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
