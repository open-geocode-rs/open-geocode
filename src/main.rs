#[cfg(test)]
mod help_contract;
#[cfg(test)]
mod test_support;

use std::{
    fs::File,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde_json::Value;

use open_geocode::{
    alloc::CountingAlloc,
    api,
    batch::{Column, CoordinateJoinOptions, GeocodeOptions, parse_field_groups, run_batch_geocode},
    bench::{
        BenchmarkFixture, PackBenchmarkOptions, PoiFixtureOptions, benchmark_pack,
        sample_poi_fixture,
    },
    builder::{
        BuildOsmOptions, Leftover,
        addresses::{
            AddressFile, AddressFiles, AddressSource, AddressSources, Coverage, address_file_meta,
            japan_chiban::JapanChiban,
        },
        build_planned_osm_pack, plan_osm_build,
    },
    calibration,
    geocode_bench::{GeocodeBenchmarkOptions, benchmark_geocode},
    ids::{self, Catalogue},
    limits::Limits,
    openaddresses::{Collection, OpenAddresses},
    pack::{Reader, RowIndex},
    parse::lattice::LatticeTagger,
    record::Layer,
    regions, resources,
    reverse::{self, PackReverseGeocoder},
    runtime::{DEFAULT_SHUTDOWN_TIMEOUT_SECS, ServeOptions, serve},
    search::{TextSearchOptions, TextSearcher},
};

#[global_allocator]
static ALLOCATOR: CountingAlloc<mimalloc::MiMalloc> = CountingAlloc::new(mimalloc::MiMalloc);

#[derive(Debug, Parser)]
#[command(name = "open-geocode")]
#[command(about = "Build and serve lightweight geocoding data packs")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Build, inspect and query a Pack.
    #[command(subcommand)]
    Pack(PackCommand),

    /// Manage shared admin and place areas.
    #[command(subcommand)]
    Areas(AreasCommand),

    /// Geocode in bulk, and score how well it does.
    #[command(subcommand)]
    Geocode(GeocodeCommand),

    /// Label address queries.
    #[command(subcommand)]
    Parse(ParseCommand),

    /// Build the fixtures the benchmarks read.
    #[command(subcommand)]
    Fixture(FixtureCommand),

    /// Serve the Runtime HTTP API and static demo files.
    Serve {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Static demo directory to serve.
        #[arg(long, default_value = "demo")]
        demo: PathBuf,

        /// Address and port to bind.
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: SocketAddr,

        /// Basemap PMTiles archive to serve at /basemap.pmtiles. Skipped if the
        /// file is absent.
        #[arg(long, default_value = "data/ontario.pmtiles")]
        basemap: PathBuf,

        /// Directory for job results. Defaults to one per port under the
        /// system's temporary directory, which some systems keep in memory.
        #[arg(long, env = "OG_JOB_DIR", value_name = "DIR")]
        job_dir: Option<PathBuf>,

        #[command(flatten)]
        limits: Limits,

        /// A host a job may call back when it ends, as `name` or `name:port`.
        /// Repeat it, or comma-separate it, for more. None by default: a
        /// callback URL a client stores would otherwise make the server
        /// reach any address it can, internal ones included.
        #[arg(
            long = "hook-host",
            env = "OG_HOOK_HOSTS",
            value_name = "HOST",
            value_delimiter = ','
        )]
        hook_hosts: Vec<String>,

        /// The URL clients reach this server by, such as
        /// `https://geo.example.com`, when a proxy stands in front of it.
        /// Every absolute URL the server hands back starts with it. Without
        /// it such a URL takes the `Host` the client connected with, over
        /// plain HTTP.
        #[arg(long, env = "OG_PUBLIC_URL", value_name = "URL", value_parser = public_url)]
        public_url: Option<String>,

        /// Longest, in seconds, the server takes to stop after Ctrl-C or
        /// SIGTERM; what is still open then is dropped. 0 drops it at once.
        #[arg(long, value_name = "SECS", default_value_t = DEFAULT_SHUTDOWN_TIMEOUT_SECS)]
        shutdown_timeout: u64,
    },

    /// Check that a running server is ready: exit 0 if its /readyz answers
    /// 200, 1 otherwise. A container health check runs it.
    Health {
        /// Address the server listens on.
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: SocketAddr,
    },
}

#[derive(Debug, Subcommand)]
enum AreasCommand {
    /// Prepare the pinned osmium outlines and source census.
    Prepare {
        /// Whole planet PBF, sorted by type and id.
        #[arg(long)]
        input: PathBuf,
        /// Directory for the filtered PBF and outlines.
        #[arg(long)]
        output: PathBuf,
    },
    /// List the countries and subdivisions each region outline holds in the pinned areas asset.
    Cover {
        /// Directory holding the pinned areas asset, filled from the release when blocks are missing.
        #[arg(long)]
        cache: PathBuf,
        /// Pinned outlines snapshot, whose regions object maps each region id to its GeoJSON geometry.
        #[arg(long)]
        outlines: PathBuf,
        /// JSON file to write.
        #[arg(long)]
        output: PathBuf,
    },
    /// Build the shared areas asset.
    Build {
        /// Whole planet PBF, sorted by type and id.
        #[arg(long)]
        input: PathBuf,

        /// Directory for the release files.
        #[arg(long)]
        output: PathBuf,

        /// Snapshot date as YYYY-MM-DD. Defaults to the PBF replication date.
        #[arg(long)]
        date: Option<String>,

        /// Compare this many points with the repaired source rings.
        #[arg(long)]
        verify_points: Option<u64>,

        /// Save or reuse the osmium output in this directory.
        #[arg(long)]
        osmium_work: Option<PathBuf>,

        /// JSON listing each prior source and its tier.
        #[arg(long)]
        continuity: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
struct OpenAddressesArgs {
    /// Add the OpenAddresses points of the areas --covers names,
    /// leaving out the ones OSM already has. Downloading needs an
    /// OpenAddresses API token in `OA_TOKEN`; the files are kept in
    /// <PACK>/openaddresses for the next build.
    #[arg(long)]
    openaddresses: bool,

    /// Add the OpenAddresses points of the areas --covers names,
    /// as --openaddresses does, read from a collection archive
    /// downloaded from batch.openaddresses.io (`collection-global.zip`)
    /// instead: no token, and nothing unpacked.
    #[arg(long, value_name = "ZIP", conflicts_with = "openaddresses")]
    openaddresses_zip: Option<PathBuf>,

    /// Also take the OpenAddresses data sets whose licence forbids
    /// commercial use, such as CC BY-NC. The Pack is then for
    /// non-commercial use only. Data sets whose licence forbids serving
    /// them at all stay out.
    #[arg(long)]
    openaddresses_non_commercial: bool,

    /// What the input covers, which decides the OpenAddresses data sets
    /// the Pack takes: a region id from the catalog, such as us, canada
    /// or planet, or an ISO 3166 code, such as US or CA-ON. Repeat it for
    /// each area. A region takes the data sets filed under it and the
    /// country-wide ones of the country it lies in, and keeps their rows
    /// inside it. --openaddresses and --openaddresses-zip need it.
    #[arg(long, value_name = "AREA", value_parser = covered_area)]
    covers: Vec<Coverage>,
}

#[derive(Debug, Args)]
struct OvertureArgs {
    /// Add openly licensed Overture Maps places. Needs duckdb on PATH.
    #[arg(long)]
    overture: bool,

    /// Read reviewed Overture place locations for this release.
    #[arg(long, value_name = "JSON", requires = "overture")]
    overture_verified: Option<PathBuf>,

    /// Clip Overture Places to GeoJSON. Give one boundary per input in input order.
    #[arg(
        long = "overture-boundary",
        value_name = "GEOJSON",
        requires = "overture"
    )]
    overture_boundaries: Vec<PathBuf>,
}

#[derive(Debug, Subcommand)]
#[expect(
    clippy::doc_markdown,
    reason = "these docs are --help text, shown as written"
)]
enum PackCommand {
    /// Build a Pack from an OSM .pbf extract, from a city up to the planet.
    Build {
        /// Input .osm.pbf file, sorted by type and id (the standard layout).
        /// Repeat it to build one Pack covering several extracts.
        #[arg(long = "input", required = true)]
        inputs: Vec<PathBuf>,

        /// Output Pack directory. The new build is published atomically.
        #[arg(long)]
        pack: PathBuf,

        /// Memory the build may hold, in MiB (64 to 1048576), beside a fixed
        /// 512 MiB and 64 MiB per worker thread. Larger inputs spill to
        /// scratch files on disk instead of using more memory. Defaults
        /// to three quarters of what this process can use, less the overhead.
        #[arg(
            long,
            value_parser = clap::value_parser!(u64).range(MIN_MEMORY_BUDGET_MB..=MAX_MEMORY_BUDGET_MB),
        )]
        memory_budget_mb: Option<u64>,

        /// Directory for scratch files. Defaults to inside the Pack directory.
        #[arg(long)]
        scratch_dir: Option<PathBuf>,

        /// The most scratch disk the build may hold at once, in MiB. Near
        /// the cap the build compresses its spill harder and merges older
        /// runs to free space; past it, it stops early and says what is
        /// live and what would fit. The scratch volume's free space caps it
        /// either way.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=1 << 30))]
        scratch_budget_mb: Option<u64>,

        /// Build even when the pre-flight check finds too little memory or
        /// disk for the input.
        #[arg(long)]
        force: bool,

        /// Go on with a build of this Pack that stopped (failed, was
        /// cancelled, ran out of disk or lost power) from its last
        /// checkpoint, when it was a build of the same inputs and options.
        /// Starts over when there is none.
        #[arg(long, conflicts_with = "fresh")]
        resume: bool,

        /// Clear what a build of this Pack that stopped left, and start
        /// over. Without --resume or --fresh, a build refuses to start
        /// beside one and says what it left.
        #[arg(long)]
        fresh: bool,

        #[command(flatten)]
        openaddresses: Box<OpenAddressesArgs>,

        #[command(flatten)]
        overture: Box<OvertureArgs>,

        /// Enrich U.S. results with TIGER address ranges and Census codes.
        #[arg(long)]
        tiger: bool,

        /// Add Japanese land registry lot points. Downloads and verifies the pinned
        /// chiban dataset in <PACK>/japan-chiban for reuse on later builds.
        #[arg(long)]
        japan_chiban: bool,

        /// Add the address points of a file: OpenAddresses GeoJSON, one
        /// feature per line, or CSV with LON, LAT, NUMBER and STREET columns,
        /// gzipped or not, with an optional AREA column for the small area
        /// (字) the address lies in. `DATASET=PATH` names the dataset its
        /// records come from; a bare path is named by its file name. Repeat
        /// it to add several. A `PATH.meta.json` beside the file may state
        /// its licence (`licence`, `url`, `attribution`) and that its
        /// numbers are land parcel numbers (`"numbers": "parcel"`).
        #[arg(long = "addresses", value_name = "[DATASET=]PATH")]
        address_files: Vec<String>,

        /// Rank places by how much their Wikidata items are read, from a
        /// QRank file (`qrank.csv.gz` from https://qrank.toolforge.org),
        /// gzipped or not. Without one, places of one name are told apart
        /// by their tags alone.
        #[arg(long, value_name = "PATH")]
        qrank: Option<PathBuf>,

        /// Give each result the timezone it lies in, from the timezone
        /// boundaries of timezone-boundary-builder. That is the GeoJSON
        /// file inside `timezones.geojson.zip` of a release at
        /// https://github.com/evansiroky/timezone-boundary-builder,
        /// unpacked. It is derived from OpenStreetMap, under the same
        /// licence. Without one, no result has a timezone.
        #[arg(long, value_name = "PATH")]
        timezones: Option<PathBuf>,
    },

    /// Inspect Pack records as readable JSON.
    Inspect {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Read one Pack record by numeric row id.
        #[arg(long)]
        row: Option<RowIndex>,

        /// Read the place, area or street of a stable id, for example
        /// osm:node:123, through the Pack's id catalogue.
        #[arg(long)]
        id: Option<String>,

        /// List records from one layer.
        #[arg(long)]
        layer: Option<String>,

        /// Number of records or rejections to print. Use 0 for no limit.
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Print rejected evidence instead of accepted records.
        #[arg(long)]
        rejections: bool,

        /// Include Boundary-Derived Context for --row or --id.
        #[arg(long)]
        context: bool,
    },

    /// Check a Pack file against its section checksums, for example after
    /// copying or downloading it.
    Verify {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,
    },

    /// Build the place table of a Pack ahead of time and write it beside
    /// the Pack, as the Pack file name with `.places` added. A server that
    /// finds it missing or out of date builds it when it opens the Pack.
    Places {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,
    },

    /// Search a Pack text index and hydrate matching records.
    Search {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Text query to search.
        #[arg(long)]
        query: String,

        /// Restrict hits to one record layer.
        #[arg(long)]
        layer: Option<String>,

        /// Number of search hits to print. Use 0 for the default.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },

    /// Reverse geocode one coordinate from a Pack spatial index.
    Reverse {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Longitude in WGS84 decimal degrees.
        #[arg(long)]
        lon: f64,

        /// Latitude in WGS84 decimal degrees.
        #[arg(long)]
        lat: f64,
    },

    /// Benchmark Pack size, open time, and query latency.
    Bench {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Optional JSON fixture with search, autocomplete, and reverse cases.
        #[arg(long)]
        queries: Option<PathBuf>,

        /// Measured runs per query case.
        #[arg(long, default_value_t = 5)]
        iterations: usize,

        /// Warmup runs per query case, excluded from latency stats.
        #[arg(long, default_value_t = 1)]
        warmup: usize,

        /// Optional output path for the JSON benchmark report.
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
#[expect(
    clippy::doc_markdown,
    reason = "these docs are --help text, shown as written"
)]
enum GeocodeCommand {
    /// Geocode CSV rows into lat/lon columns using a Pack text index.
    Batch(Box<BatchGeocodeArgs>),

    /// Score forward geocoding against authoritative coordinates, in frozen
    /// distance buckets plus geohash agreement.
    Bench {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// JSON fixture of cases carrying expect_lat/expect_lon.
        #[arg(long)]
        queries: PathBuf,

        /// Candidates inspected per query. At least 5, for hit@5.
        #[arg(long, default_value_t = 10)]
        limit: usize,

        /// Optional output path for the JSON report.
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Fit the Pack's answer confidence to held-out address points: each is
    /// written as messy queries, searched, and its answers judged right or
    /// wrong. The model is written beside the Pack file, replacing any
    /// before it. From then on every answer to a query that states a house
    /// number carries a `confidence`; answers to other queries carry none,
    /// except a `fallback`, which always carries 0.
    Calibrate {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Held-out address points, in the layouts `pack build --addresses`
        /// reads, never ones the Pack was built from. `DATASET=PATH` names
        /// the dataset; a bare path is named by its file name. Repeat it to
        /// add several.
        #[arg(long = "addresses", value_name = "[DATASET=]PATH", required = true)]
        address_files: Vec<String>,

        /// Rows drawn from each file.
        #[arg(long, default_value_t = 1000)]
        rows: usize,

        /// Messy queries written of each row.
        #[arg(long, default_value_t = 3)]
        variants: usize,

        /// Seed of the draws; the same Pack, rows and seed fit the same model.
        #[arg(long, default_value_t = 1)]
        seed: u64,

        /// How far from its row's point, in metres, an answer may lie and
        /// still be right.
        #[arg(long, default_value_t = 100.0)]
        radius_m: f64,
    },
}

#[derive(Debug, Subcommand)]
enum ParseCommand {
    /// Label the tokens of an address query with the Pack's parser, and print
    /// its best labellings.
    Query {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Address query to label.
        query: String,
    },
}

#[derive(Debug, Subcommand)]
enum FixtureCommand {
    /// Sample a seeded answer key of named POIs for `pack bench`: each case
    /// queries "<name>, <locality>" and expects that POI.
    SamplePoi {
        /// Pack directory or Pack file.
        #[arg(long)]
        pack: PathBuf,

        /// Number of POIs to draw.
        #[arg(long, default_value_t = 500)]
        count: usize,

        /// Seed of the draw; the same Pack and seed give the same fixture.
        #[arg(long, default_value_t = 1)]
        seed: u64,

        /// Output path for the fixture JSON.
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Debug, Args)]
struct BatchGeocodeArgs {
    /// Pack directory or Pack file. Required with --address-fields.
    #[arg(long)]
    pack: Option<PathBuf>,

    /// Input CSV path.
    #[arg(long)]
    input: PathBuf,

    /// Clean output CSV path. Input columns are preserved and lat/lon are added or filled.
    #[arg(long)]
    output: PathBuf,

    /// Audit CSV path.
    #[arg(long)]
    audit: PathBuf,

    /// Comma-separated address columns to try as one query candidate. Repeat for fallbacks.
    #[arg(long = "address-fields")]
    address_fields: Vec<String>,

    /// Optional locality/city column used for engine context validation.
    #[arg(long)]
    locality_field: Option<String>,

    /// Optional region/province/state column used for engine context validation.
    #[arg(long)]
    region_field: Option<String>,

    /// Optional postal-code column used for engine context validation.
    #[arg(long)]
    postcode_field: Option<String>,

    /// Optional layer filter passed to the engine searcher.
    #[arg(long)]
    layer: Option<String>,

    /// ISO 3166-1 alpha-2 codes to answer from, comma-separated; default
    /// every country the Pack covers.
    #[arg(long = "country", value_delimiter = ',')]
    countries: Vec<String>,

    /// Number of engine candidates to inspect per query. Use 0 for the engine default.
    #[arg(long, default_value_t = 10)]
    limit: usize,

    /// Latitude output column name.
    #[arg(long, default_value = "lat")]
    lat_column: String,

    /// Longitude output column name.
    #[arg(long, default_value = "lon")]
    lon_column: String,

    /// Copy coordinates from another CSV instead of geocoding address fields.
    #[arg(long)]
    join_coordinates_from: Option<PathBuf>,

    /// Key column used with --join-coordinates-from.
    #[arg(long)]
    join_key: Option<String>,

    /// Latitude column in the joined CSV.
    #[arg(long, default_value = "lat")]
    join_lat_column: String,

    /// Longitude column in the joined CSV.
    #[arg(long, default_value = "lon")]
    join_lon_column: String,
}

const MIN_MEMORY_BUDGET_MB: u64 = 64;
const MAX_MEMORY_BUDGET_MB: u64 = 1 << 20;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Areas(AreasCommand::Cover {
            cache,
            outlines,
            output,
        }) => {
            let cover = open_geocode::builder::osm::areas::extract_areas(&cache, &outlines)?;
            let mut json = serde_json::to_vec_pretty(&cover)?;
            json.push(b'\n');
            std::fs::write(&output, json)
                .with_context(|| format!("failed to write {}", output.display()))?;
            Ok(())
        }
        Commands::Areas(AreasCommand::Prepare { input, output }) => {
            open_geocode::builder::osm::areas::prepare_outlines(&input, &output)?;
            Ok(())
        }
        Commands::Areas(AreasCommand::Build {
            input,
            output,
            date,
            verify_points,
            osmium_work,
            continuity,
        }) => {
            open_geocode::builder::osm::areas::build_from(
                &input,
                &output,
                date.as_deref(),
                verify_points.unwrap_or_default(),
                osmium_work.as_deref(),
                continuity.as_deref(),
            )?;
            Ok(())
        }
        Commands::Pack(PackCommand::Build {
            inputs,
            pack,
            memory_budget_mb,
            scratch_dir,
            scratch_budget_mb,
            force,
            resume,
            fresh,
            openaddresses,
            overture,
            tiger,
            japan_chiban,
            address_files,
            qrank,
            timezones,
        }) => {
            resources::opt_out_of_power_throttling();
            resources::yield_to_interactive_programs();
            let addresses = address_sources(&pack, *openaddresses, japan_chiban, &address_files)?;
            let OvertureArgs {
                overture,
                overture_verified,
                overture_boundaries,
            } = *overture;
            let options = BuildOsmOptions {
                inputs,
                pack,
                addresses,
                qrank,
                timezones,
                overture,
                overture_verified,
                overture_boundaries: overture_boundaries.into_iter().map(Some).collect(),
                overture_cache: None,
                tiger,
                memory_budget_bytes: memory_budget_mb
                    .map(|mb| usize::try_from(mb << 20))
                    .transpose()
                    .context("--memory-budget-mb is larger than this machine can address")?,
                scratch_dir,
                scratch_budget_bytes: scratch_budget_mb.map(|mb| mb << 20),
                force,
                leftover: match (resume, fresh) {
                    (true, _) => Leftover::Resume,
                    (_, true) => Leftover::Clear,
                    _ => Leftover::Refuse,
                },
                ..BuildOsmOptions::default()
            };
            let staffed = plan_osm_build(&options)?
                .staff_global_pool()
                .context("failed to start the build's worker threads")?;
            let plan = staffed.plan();
            let found = &plan.resources;
            eprintln!(
                "{} MiB memory budget ({}) and {} MiB beside it, {} threads; {} usable CPUs ({}), {} MiB memory available ({})",
                plan.memory_budget_bytes >> 20,
                if plan.memory_budget_derived {
                    "derived"
                } else {
                    "set"
                },
                plan.untracked_bytes >> 20,
                rayon::current_num_threads(),
                found.usable_cpus,
                found.cpu_limit,
                found.available_memory_bytes >> 20,
                found.memory_limit,
            );
            let report = build_planned_osm_pack(&options, staffed)?;
            eprint!("{}", report.stage_table());
            write_json(&serde_json::json!({
                "records": report.output.record_count,
                "rejections": report.output.rejection_count,
                "pack_bytes": report.output.pack_bytes,
                "scratch_spilled_bytes": report.scratch.spilled_bytes,
                "scratch_peak_bytes": report.scratch.peak_live_bytes,
                "seconds": report.phases.total_ms as f64 / 1000.0,
            }))
        }
        Commands::Pack(PackCommand::Inspect {
            pack,
            row,
            id,
            layer,
            limit,
            rejections,
            context,
        }) => inspect_pack(pack, row, id, layer, limit, rejections, context),
        Commands::Pack(PackCommand::Verify { pack }) => {
            let reader = Reader::open(pack)?;
            reader.verify()?;
            write_json(&serde_json::json!({
                "path": reader.path().display().to_string(),
                "sections": reader.container().sections().len(),
                "bytes": reader.container().file_size(),
                "verified": true,
            }))
        }
        Commands::Pack(PackCommand::Places { pack }) => {
            let started = std::time::Instant::now();
            let reader = Reader::open(pack)?;
            let builder = open_geocode::pack::places::build(&reader)?;
            let entries = builder.len();
            let path = open_geocode::pack::places::sidecar_path(reader.path());
            builder.write(&path, reader.container().fingerprint())?;
            write_json(&serde_json::json!({
                "path": path.display().to_string(),
                "entries": entries,
                "bytes": std::fs::metadata(&path)?.len(),
                "seconds": started.elapsed().as_secs_f64(),
            }))
        }
        Commands::Pack(PackCommand::Search {
            pack,
            query,
            layer,
            limit,
        }) => search_pack(pack, query, layer, limit),
        Commands::Pack(PackCommand::Reverse { pack, lon, lat }) => reverse_pack(pack, lon, lat),
        Commands::Parse(ParseCommand::Query { pack, query }) => parse_query(&pack, &query),
        Commands::Pack(PackCommand::Bench {
            pack,
            queries,
            iterations,
            warmup,
            output,
        }) => bench_pack(pack, queries, iterations, warmup, output.as_deref()),
        Commands::Geocode(GeocodeCommand::Bench {
            pack,
            queries,
            limit,
            output,
        }) => {
            let report = benchmark_geocode(&GeocodeBenchmarkOptions {
                pack,
                fixture: queries,
                limit,
                output: None,
            })?;
            write_json_to(&serde_json::to_value(report)?, output.as_deref())
        }
        Commands::Geocode(GeocodeCommand::Calibrate {
            pack,
            address_files,
            rows,
            variants,
            seed,
            radius_m,
        }) => {
            let report = calibration::run(&calibration::Options {
                pack,
                files: address_files_of(&address_files)?,
                rows,
                variants,
                seed,
                radius_m,
            })?;
            write_json(&serde_json::to_value(report)?)
        }
        Commands::Fixture(FixtureCommand::SamplePoi {
            pack,
            count,
            seed,
            output,
        }) => {
            let fixture = sample_poi_fixture(&PoiFixtureOptions { pack, count, seed })?;
            let cases = fixture.search.len();
            write_fixture_to_path(&fixture, &output)?;
            write_json(&serde_json::json!({
                "cases": cases,
                "output": output.display().to_string(),
            }))
        }
        Commands::Geocode(GeocodeCommand::Batch(args)) => batch_geocode(*args),
        Commands::Serve {
            pack,
            demo,
            bind,
            basemap,
            job_dir,
            limits,
            hook_hosts,
            public_url,
            shutdown_timeout,
        } => {
            serve(ServeOptions {
                pack,
                demo: Some(demo),
                bind,
                basemap: Some(basemap),
                job_dir,
                limits,
                hook_hosts,
                public_url,
                shutdown_timeout: Duration::from_secs(shutdown_timeout),
            })
            .await?;
            Ok(())
        }
        Commands::Health { bind } => health(bind),
    }
}

fn health(bind: SocketAddr) -> Result<()> {
    let agent_ignoring_env_proxy: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .into();
    agent_ignoring_env_proxy
        .get(&format!("http://{bind}/readyz"))
        .call()
        .with_context(|| format!("server at {bind} is not ready"))?;
    Ok(())
}

fn covered_area(value: &str) -> std::result::Result<Coverage, String> {
    regions::tree().coverage_named(value).ok_or_else(|| {
        format!(
            "{value} is neither a catalog region id, such as us, canada or planet, nor an ISO 3166 code, such as US or CA-ON"
        )
    })
}

fn address_sources(
    pack: &Path,
    openaddresses: OpenAddressesArgs,
    japan_chiban: bool,
    files: &[String],
) -> Result<Option<Arc<dyn AddressSource>>> {
    let OpenAddressesArgs {
        openaddresses: download,
        openaddresses_zip: collection,
        openaddresses_non_commercial: non_commercial,
        covers,
    } = openaddresses;
    let mut sources: Vec<Arc<dyn AddressSource>> = Vec::new();
    if download || collection.is_some() {
        let flag = if download {
            "--openaddresses"
        } else {
            "--openaddresses-zip"
        };
        let coverage = covers.into_iter().reduce(Coverage::join).with_context(|| {
            format!(
                "{flag} needs --covers to name what the input covers: a catalog region id, such as us or planet, or an ISO 3166 code, such as US or CA-ON. Repeat it for each area, as in --covers us --covers canada"
            )
        })?;
        sources.push(match collection {
            Some(collection) => {
                Arc::new(Collection::new(collection, coverage).non_commercial(non_commercial))
            }
            None => Arc::new(
                OpenAddresses::from_env(pack.join("openaddresses"), coverage)?
                    .non_commercial(non_commercial),
            ),
        });
    }
    let files = address_files_of(files)?;
    if japan_chiban {
        anyhow::ensure!(
            files
                .iter()
                .all(|file| file.dataset != JapanChiban::DATASET),
            "--japan-chiban already imports the {} dataset",
            JapanChiban::DATASET
        );
        sources.push(Arc::new(JapanChiban::new(pack)));
    }
    if !files.is_empty() {
        sources.push(Arc::new(AddressFiles(files)));
    }
    Ok(match sources.len() {
        0 => None,
        1 => sources.pop(),
        _ => Some(Arc::new(AddressSources(sources))),
    })
}

fn address_files_of(files: &[String]) -> Result<Vec<AddressFile>> {
    files
        .iter()
        .map(|file| {
            let (dataset, path) = match file.split_once('=') {
                Some((dataset, path)) if !dataset.is_empty() => {
                    (dataset.to_string(), PathBuf::from(path))
                }
                _ => {
                    let path = PathBuf::from(file);
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .and_then(|name| name.split('.').next())
                        .filter(|name| !name.is_empty())
                        .with_context(|| format!("--addresses {file} names no file"))?
                        .to_string();
                    (name, path)
                }
            };
            let meta = address_file_meta(&path)?;
            Ok(AddressFile {
                dataset,
                path,
                entry: None,
                area: None,
                excluded: Vec::new(),
                outlines: Vec::new(),
                meta,
            })
        })
        .collect()
}

fn inspect_pack(
    pack: PathBuf,
    row: Option<RowIndex>,
    id: Option<String>,
    layer: Option<String>,
    limit: usize,
    rejections: bool,
    include_context: bool,
) -> Result<()> {
    let reader = Reader::open(pack)?;
    let output = if rejections {
        serde_json::to_value(reader.rejections(limit)?)?
    } else if let Some(row) = row {
        inspect_record_json(&reader, row, include_context)?
    } else if let Some(id) = id {
        inspect_record_by_source_id_json(&reader, &id, include_context)?
    } else if let Some(layer) = layer {
        serde_json::to_value(reader.records_json_by_layer(&layer, limit)?)?
    } else {
        let mut info = serde_json::json!({
            "path": reader.path().display().to_string(),
            "manifest": reader.manifest(),
            "sections": reader.section_sizes(),
        });
        if let Some(notices) = reader.overture_notices()? {
            info["overture_notices"] = Value::String(notices);
        }
        info
    };

    write_json(&output)
}

fn inspect_record_by_source_id_json(
    reader: &Reader,
    source_id: &str,
    include_context: bool,
) -> Result<Value> {
    let Some(catalogue) = Catalogue::open(reader.container())? else {
        bail!("this Pack has no id catalogue: rebuild it, or inspect by --row");
    };
    let Some(id) = ids::parse(source_id)? else {
        bail!("only places and areas are found by id; {source_id} is neither");
    };
    let found = catalogue.find_id(reader.records(), &id)?;
    match found.as_slice() {
        [] => bail!("no place, area or street has id {source_id}"),
        [record_id] => inspect_record_json(reader, record_id.index(), include_context),
        records => Ok(Value::Array(
            records
                .iter()
                .map(|record_id| inspect_record_json(reader, record_id.index(), include_context))
                .collect::<Result<_>>()?,
        )),
    }
}

fn inspect_record_json(
    reader: &Reader,
    record_id: RowIndex,
    include_context: bool,
) -> Result<Value> {
    let mut value = reader.record_json(record_id)?;
    if !include_context {
        return Ok(value);
    }

    let boundary_context = boundary_context_json(reader, record_id)?;
    let Some(object) = value.as_object_mut() else {
        bail!("record JSON must be an object");
    };
    object.insert("boundary_context".to_string(), boundary_context);
    Ok(value)
}

fn boundary_context_json(reader: &Reader, record_id: RowIndex) -> Result<Value> {
    let Some(context) = reader.boundary_context(record_id)? else {
        return Ok(serde_json::json!(null));
    };
    let mut object = serde_json::Map::new();
    object.insert("flags".to_string(), serde_json::json!(context.flags));

    {
        let tuple = context.admin_context;
        for (key, value) in [
            ("country", tuple.country_record_id()),
            ("region", tuple.region_record_id()),
            ("district", tuple.district_record_id()),
            ("locality", tuple.locality_record_id()),
            ("neighbourhood", tuple.neighbourhood_record_id()),
            ("place", tuple.place_record_id()),
        ] {
            if let Some(parent_id) = value
                && let Some(record) = reader.context_record(parent_id)?
            {
                object.insert(
                    key.to_string(),
                    serde_json::json!({
                        "record_id": parent_id,
                        "id": record.id,
                        "label": record.label,
                        "name": record.name,
                        "layer": record.layer,
                    }),
                );
            }
        }
    }

    Ok(Value::Object(object))
}

fn write_json(value: &Value) -> Result<()> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    serde_json::to_writer_pretty(&mut lock, &value)?;
    writeln!(lock)?;
    Ok(())
}

fn write_fixture_to_path(fixture: &BenchmarkFixture, output: &Path) -> Result<()> {
    create_output_dir(output)?;
    let body = fixture
        .search
        .iter()
        .map(|case| Ok(format!("    {}", serde_json::to_string(case)?)))
        .collect::<Result<Vec<_>>>()?
        .join(",\n");
    std::fs::write(output, format!("{{\n  \"search\": [\n{body}\n  ]\n}}\n"))?;
    Ok(())
}

fn create_output_dir(output: &Path) -> Result<()> {
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn write_json_to(value: &Value, output: Option<&Path>) -> Result<()> {
    let Some(output) = output else {
        return write_json(value);
    };
    create_output_dir(output)?;
    serde_json::to_writer_pretty(File::create(output)?, value)?;
    Ok(())
}

fn parse_query(pack: &Path, query: &str) -> Result<()> {
    let tagger = LatticeTagger::open(pack)?;
    let parses = tagger.parse(query);
    let Some(best) = parses.first() else {
        bail!("the query has no words to label");
    };
    let width = best
        .tokens
        .iter()
        .map(|tagged| tagged.token.chars().count())
        .max()
        .unwrap_or_default();
    for tagged in &best.tokens {
        println!("{:width$}  {}", tagged.token, tagged.label.name());
    }
    println!();
    for (rank, parse) in parses.iter().enumerate() {
        let country = parse
            .country
            .map_or_else(|| "--".to_string(), |code| code.to_string());
        let labelled = parse
            .pieces
            .iter()
            .map(|tagged| format!("{}/{}", tagged.token, tagged.label.name()))
            .collect::<Vec<_>>()
            .join(" ");
        let nesting = format!("{:?}", parse.nesting).to_lowercase();
        println!(
            "{}. {:8.3} {country}  {labelled}  {nesting}",
            rank + 1,
            parse.score
        );
    }
    Ok(())
}

fn search_pack(pack: PathBuf, query: String, layer: Option<String>, limit: usize) -> Result<()> {
    let pack = Arc::new(Reader::open(pack)?);
    let mut searcher = TextSearcher::from_pack(Arc::clone(&pack))?;
    let places = layer.as_deref() == Some(Layer::Poi.as_str());
    if places {
        searcher = searcher.places();
    }
    let hits = searcher.search(&TextSearchOptions {
        query: query.clone(),
        limit,
        layer: layer.filter(|_| !places),
        countries: Vec::new(),
        focus: None,
        bbox: None,
    })?;
    write_json(&serde_json::to_value(api::forward_collection(
        &pack, query, hits,
    )?)?)
}

fn reverse_pack(pack: PathBuf, lon: f64, lat: f64) -> Result<()> {
    let pack = Arc::new(Reader::open(pack)?);
    let geocoder = PackReverseGeocoder::from_pack(Arc::clone(&pack))?;
    let response = geocoder.reverse(reverse::GeocodeOptions::at(lon, lat))?;
    write_json(&serde_json::to_value(api::reverse_collection(
        &pack, &response,
    )?)?)
}

fn bench_pack(
    pack: PathBuf,
    queries: Option<PathBuf>,
    iterations: usize,
    warmup: usize,
    output: Option<&Path>,
) -> Result<()> {
    let report = benchmark_pack(&PackBenchmarkOptions {
        pack,
        queries,
        iterations,
        warmup,
    })?;
    write_json_to(&serde_json::to_value(report)?, output)
}

fn batch_geocode(args: BatchGeocodeArgs) -> Result<()> {
    let BatchGeocodeArgs {
        pack,
        input,
        output,
        audit,
        address_fields,
        locality_field,
        region_field,
        postcode_field,
        layer,
        countries,
        limit,
        lat_column,
        lon_column,
        join_coordinates_from,
        join_key,
        join_lat_column,
        join_lon_column,
    } = args;
    let address_field_groups = parse_field_groups(&address_fields)?;
    let join = if let Some(path) = join_coordinates_from {
        let key_column = join_key.context("--join-key is required with --join-coordinates-from")?;
        Some(CoordinateJoinOptions {
            path,
            key_column,
            lat_column: join_lat_column,
            lon_column: join_lon_column,
        })
    } else {
        None
    };
    let report = run_batch_geocode(&GeocodeOptions {
        pack,
        input,
        output: output.clone(),
        audit: Some(audit.clone()),
        address_field_groups,
        locality_field: locality_field.map(Column::Named),
        region_field: region_field.map(Column::Named),
        postcode_field: postcode_field.map(Column::Named),
        layer,
        countries,
        limit,
        lat_column,
        lon_column,
        join,
        ..GeocodeOptions::default()
    })?;
    write_json(&serde_json::json!({
        "rows": report.rows,
        "resolved": report.resolved,
        "fallback": report.fallback,
        "output": output.display().to_string(),
        "audit": audit.display().to_string(),
    }))
}

fn public_url(value: &str) -> std::result::Result<String, String> {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .ok_or("must start with http:// or https://")?;
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || rest.contains(['?', '#', ' ']) {
        return Err("must name a host, with no query or fragment".to_string());
    }
    Ok(value.trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn contract_help() {
        use clap::CommandFactory;
        crate::help_contract::assert_help("open-geocode.txt", super::Cli::command());
    }

    #[test]
    fn a_public_url_is_an_http_origin_with_an_optional_path() {
        assert_eq!(
            super::public_url("https://geo.example.com/og/").as_deref(),
            Ok("https://geo.example.com/og")
        );
        for refused in [
            "geo.example.com",
            "ftp://geo.example.com",
            "https://",
            "https://x?y=1",
        ] {
            assert!(super::public_url(refused).is_err(), "{refused}");
        }
    }

    use clap::Parser;

    use super::*;

    #[test]
    fn address_metadata_requires_terms_for_attribution() {
        let dir = crate::test_support::TempDir::new("address-metadata");
        let source = dir.join("addresses.csv");
        let metadata = dir.join("addresses.csv.meta.json");
        std::fs::write(&metadata, r#"{"attribution":"Publisher"}"#).expect("write metadata");
        assert!(super::address_file_meta(&source).is_err());
        for text in [
            r#"{"licence":"ODbL","attribution":"Publisher"}"#,
            r#"{"url":"https://example.test/terms","attribution":"Publisher"}"#,
        ] {
            std::fs::write(&metadata, text).expect("write metadata");
            let licence = super::address_file_meta(&source)
                .expect("valid metadata")
                .expect("metadata")
                .licence
                .expect("licence");
            assert_eq!(licence.attribution.as_deref(), Some("Publisher"));
        }
    }

    fn build_budget(value: Option<&str>) -> Result<Option<u64>, clap::Error> {
        let mut args = vec![
            "open-geocode",
            "pack",
            "build",
            "--input",
            "in.osm.pbf",
            "--pack",
            "pack",
        ];
        if let Some(value) = value {
            args.extend(["--memory-budget-mb", value]);
        }
        match Cli::try_parse_from(args)?.command {
            Commands::Pack(PackCommand::Build {
                memory_budget_mb, ..
            }) => Ok(memory_budget_mb),
            _ => unreachable!("parsed a build command"),
        }
    }

    #[test]
    fn memory_budget_must_be_usable() {
        assert!(build_budget(Some("0")).is_err());
        assert!(build_budget(Some("63")).is_err());
        assert!(build_budget(Some("99999999999999999")).is_err());
        assert_eq!(build_budget(Some("64")).expect("minimum"), Some(64));
        assert_eq!(build_budget(Some("16384")).expect("planet"), Some(16_384));
        assert_eq!(build_budget(None).expect("derived"), None);
    }

    fn non_commercial_collection(path: &Path) {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).expect("zip"));
        let stored = zip::write::SimpleFileOptions::default();
        zip.start_file("us/wa/spokane-addresses-county.geojson", stored)
            .expect("entry");
        zip.write_all(
            br#"{"type":"Feature","properties":{"number":"2","street":"Main Street"},"geometry":{"type":"Point","coordinates":[-117.4,47.66]}}"#,
        )
        .expect("write");
        zip.start_file("us/wa/spokane-addresses-county.geojson.meta", stored)
            .expect("meta");
        zip.write_all(
            br#"{"id":11,"source_name":"us/wa/spokane","layer":"addresses","name":"county","license":{"text":"CC BY-NC-SA 4.0"}}"#,
        )
        .expect("write");
        zip.finish().expect("finish");
    }

    fn address_sources_of(extra: &[&str]) -> Result<Option<Arc<dyn AddressSource>>> {
        let mut args = vec![
            "open-geocode",
            "pack",
            "build",
            "--input",
            "in.osm.pbf",
            "--pack",
            "pack",
        ];
        args.extend(extra);
        let Commands::Pack(PackCommand::Build { openaddresses, .. }) =
            Cli::try_parse_from(args)?.command
        else {
            unreachable!("parsed a build command")
        };
        address_sources(Path::new("pack"), *openaddresses, false, &[])
    }

    #[test]
    fn the_non_commercial_flag_reaches_the_openaddresses_source() {
        let dir = crate::test_support::TempDir::new("flag");
        let archive = dir.join("collection.zip");
        non_commercial_collection(&archive);
        let picked = |extra: &[&str]| {
            let mut args = vec![
                "--openaddresses-zip",
                archive.to_str().expect("utf-8 path"),
                "--covers",
                "US",
            ];
            args.extend(extra);
            let picked = address_sources_of(&args)
                .expect("sources")
                .expect("a collection")
                .pick()
                .expect("picked");
            (
                args.contains(&"--openaddresses-non-commercial"),
                picked
                    .files
                    .into_iter()
                    .map(|file| file.dataset)
                    .collect::<Vec<_>>(),
                picked.left_out,
            )
        };
        let default = picked(&[]);
        let non_commercial = picked(&["--openaddresses-non-commercial"]);
        assert_eq!(
            default,
            (
                false,
                Vec::new(),
                vec![
                    "openaddresses:us/wa/spokane left out: its licence forbids commercial use (\"CC BY-NC-SA 4.0\"); --openaddresses-non-commercial takes it for a non-commercial Pack".to_string()
                ]
            )
        );
        assert_eq!(
            non_commercial,
            (
                true,
                vec!["openaddresses:us/wa/spokane".to_string()],
                Vec::new()
            )
        );
    }

    #[test]
    fn openaddresses_without_an_area_named_is_refused() {
        let refused = |args: &[&str]| {
            address_sources_of(args)
                .map(|_| ())
                .expect_err("refused")
                .to_string()
        };
        assert_eq!(
            refused(&["--openaddresses"]),
            "--openaddresses needs --covers to name what the input covers: a catalog region id, such as us or planet, or an ISO 3166 code, such as US or CA-ON. Repeat it for each area, as in --covers us --covers canada"
        );
        assert_eq!(
            refused(&["--openaddresses-zip", "collection.zip"]),
            "--openaddresses-zip needs --covers to name what the input covers: a catalog region id, such as us or planet, or an ISO 3166 code, such as US or CA-ON. Repeat it for each area, as in --covers us --covers canada"
        );
        assert_eq!(
            refused(&[
                "--openaddresses-zip",
                "collection.zip",
                "--covers",
                "atlantis"
            ]),
            "error: invalid value 'atlantis' for '--covers <AREA>': atlantis is neither a catalog region id, such as us, canada or planet, nor an ISO 3166 code, such as US or CA-ON\n\nFor more information, try '--help'.\n"
        );
    }

    fn readyz_stub(status: &'static str) -> (SocketAddr, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let stub = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("request line");
            let mut header = String::new();
            while reader.read_line(&mut header).expect("header") > 2 {
                header.clear();
            }
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n"
            )
            .expect("respond");
            request_line
        });
        (addr, stub)
    }

    #[test]
    fn health_passes_when_readyz_answers_200() {
        let (addr, stub) = readyz_stub("200 OK");
        let checked = health(addr);
        assert_eq!(stub.join().expect("stub"), "GET /readyz HTTP/1.1\r\n");
        checked.expect("ready");
    }

    #[test]
    fn health_fails_when_readyz_answers_503() {
        let (addr, stub) = readyz_stub("503 Service Unavailable");
        let error = health(addr).expect_err("not ready");
        stub.join().expect("stub");
        assert_eq!(error.to_string(), format!("server at {addr} is not ready"));
        assert!(matches!(
            error.downcast_ref::<ureq::Error>(),
            Some(ureq::Error::StatusCode(503))
        ));
    }

    #[test]
    fn health_fails_when_nothing_listens() {
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port");
        let error = health(addr).expect_err("nothing listens");
        assert_eq!(error.to_string(), format!("server at {addr} is not ready"));
        assert!(matches!(
            error.downcast_ref::<ureq::Error>(),
            Some(ureq::Error::Io(io)) if io.kind() == std::io::ErrorKind::ConnectionRefused
        ));
    }

    #[cfg(target_env = "musl")]
    #[test]
    fn c_malloc_is_mimalloc_on_musl() {
        // In libmimalloc-sys only behind its `extended` bindings; the C symbol
        // is always built.
        unsafe extern "C" {
            fn mi_is_in_heap_region(pointer: *const std::ffi::c_void) -> bool;
        }
        // The size of zstd's decompression context, the C allocation musl maps
        // and unmaps per Tantivy term-dictionary block.
        // SAFETY: malloc has no preconditions; the pointer is freed once below.
        let pointer = unsafe { libc::malloc(95_992) };
        assert!(!pointer.is_null());
        // SAFETY: only compares the address with mimalloc's regions.
        let owned = unsafe { mi_is_in_heap_region(pointer) };
        // SAFETY: from malloc above, freed once.
        unsafe { libc::free(pointer) };
        assert!(owned, "C malloc is musl's, not mimalloc's");
    }
}
