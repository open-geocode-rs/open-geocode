pub mod addresses;
pub mod osm;
mod places;

#[doc(hidden)]
pub fn check_overture_duckdb() -> crate::error::Result<()> {
    places::overture::check_duckdb()
}
pub mod plan;
pub mod progress;
pub mod qrank;
pub mod report;
pub mod resume;
pub mod training;

pub use osm::{
    BuildOsmOptions, build_osm_pack, build_planned_osm_pack, plan_osm_build, replication_timestamp,
};
pub use plan::{BuildPlan, StaffedPlan, plan_build};
pub use progress::{BuildObserver, BuildStage, LiveStage, StageUnit, TerminalObserver};
pub use report::{
    AcceptedCounts, BuilderReport, CandidateDispositionCounts, CheckpointReport,
    CompletenessCounts, GeometryResolutionCounts, IssueAuditCounts, PackOutputReport, PhaseTimings,
    QRankReport, RejectedCounts, ResumeReport, ScannedCounts, ScratchReport, ValidationAuditCounts,
};
pub use resume::Leftover;

impl crate::pack::InGeneration<crate::pack::Writer> {
    pub fn finish(self) -> crate::Result<crate::pack::Manifest> {
        let scratch = std::sync::Arc::clone(self.scratch());
        let memory = std::sync::Arc::clone(&self.memory);
        let sorter_bytes = self.sorter_bytes;
        let (mut sealed, _) = self.seal()?;
        crate::structured::add_to(&mut sealed, &scratch, &memory, sorter_bytes)?;
        crate::ids::add_to(&mut sealed, &scratch, &memory, sorter_bytes)?;
        crate::search::prefix_lists::add_to(&mut sealed, &scratch, &memory, sorter_bytes)?;
        crate::search::famed::add_to(&mut sealed, &scratch, &memory, sorter_bytes)?;
        sealed.publish()
    }
}
