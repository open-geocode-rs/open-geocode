use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub(crate) const OTHER_CPUS: &str = "0-7";
const LOAD_FIRST_CPU: u32 = 8;
pub(crate) const LOAD_CORES: u32 = 8;
pub(crate) const SUT_FIRST_CPU: u32 = LOAD_FIRST_CPU + LOAD_CORES;
pub(crate) const SUT_MAX_CPUS: u32 = 16;
const PINNED_UNITS: [&str; 3] = ["system.slice", "user.slice", "init.scope"];
const SUT_SLICE: &str = "sut.slice";
const SUT_CGROUP: &str = "/sys/fs/cgroup/sut.slice";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct BoxSize {
    pub cpus: u32,
    pub mem_mib: u64,
}

impl BoxSize {
    pub(crate) const BIG: BoxSize = BoxSize {
        cpus: 16,
        mem_mib: 64 * 1024,
    };

    pub(crate) fn cpu_list(&self) -> String {
        cpu_list(SUT_FIRST_CPU, self.cpus)
    }

    pub(crate) fn label(&self) -> String {
        format!("{}cpu-{}", self.cpus, mib_label(self.mem_mib))
    }
}

fn cpu_list(first: u32, count: u32) -> String {
    if count == 1 {
        first.to_string()
    } else {
        format!("{}-{}", first, first + count - 1)
    }
}

fn load_cpu_list() -> String {
    cpu_list(LOAD_FIRST_CPU, LOAD_CORES)
}

pub(crate) fn mib_label(mib: u64) -> String {
    if mib.is_multiple_of(1024) {
        format!("{}GiB", mib / 1024)
    } else {
        format!("{mib}MiB")
    }
}

struct Cleanup {
    pinned: bool,
    engines: Vec<PathBuf>,
    children: Vec<u32>,
}

static CLEANUP: Mutex<Cleanup> = Mutex::new(Cleanup {
    pinned: false,
    engines: Vec::new(),
    children: Vec::new(),
});

pub(crate) fn cleanup() {
    let (pinned, engines, children) = {
        let mut c = CLEANUP.lock().unwrap_or_else(PoisonError::into_inner);
        let out = (
            c.pinned,
            std::mem::take(&mut c.engines),
            std::mem::take(&mut c.children),
        );
        c.pinned = false;
        out
    };
    for pid in children {
        // SAFETY: kill(2) reads only its two integer arguments, so any pid is sound.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    }
    for dir in engines {
        if let Err(e) = crate::engine::compose_down(&dir) {
            eprintln!("cleanup: compose down in {}: {e:#}", dir.display());
        }
    }
    if pinned {
        for unit in PINNED_UNITS {
            if let Err(e) = sudo(&[
                "systemctl",
                "set-property",
                "--runtime",
                unit,
                "AllowedCPUs=",
            ]) {
                eprintln!("cleanup: restoring {unit}: {e:#}");
            }
        }
        eprintln!(
            "host restored: {} back on all CPUs",
            PINNED_UNITS.join(", ")
        );
    }
}

pub(crate) fn install_signal_handler() -> Result<()> {
    ctrlc::set_handler(|| {
        eprintln!("\ninterrupted: restoring the host");
        cleanup();
        std::process::exit(130);
    })
    .context("installing the signal handler")
}

pub(crate) fn register_engine(dir: &Path) {
    let mut c = CLEANUP.lock().unwrap_or_else(PoisonError::into_inner);
    if !c.engines.iter().any(|d| d == dir) {
        c.engines.push(dir.to_path_buf());
    }
}

pub(crate) fn unregister_engine(dir: &Path) {
    CLEANUP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .engines
        .retain(|d| d != dir);
}

pub(crate) fn register_child(pid: u32) {
    CLEANUP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .children
        .push(pid);
}

pub(crate) fn unregister_child(pid: u32) {
    CLEANUP
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .children
        .retain(|p| *p != pid);
}

pub(crate) struct HostGuard(());

impl Drop for HostGuard {
    fn drop(&mut self) {
        cleanup();
    }
}

impl HostGuard {
    fn arm() -> HostGuard {
        CLEANUP
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pinned = true;
        HostGuard(())
    }
}

pub(crate) fn pin() -> Result<HostGuard> {
    let guard = HostGuard::arm();
    for unit in PINNED_UNITS {
        sudo(&[
            "systemctl",
            "set-property",
            "--runtime",
            unit,
            &format!("AllowedCPUs={OTHER_CPUS}"),
        ])?;
    }
    Ok(guard)
}

pub(crate) fn sudo(args: &[&str]) -> Result<()> {
    let out = Command::new("sudo")
        .arg("-n")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running sudo {}", args.join(" ")))?;
    ensure!(
        out.status.success(),
        "sudo {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

pub(crate) fn set_sut(b: BoxSize) -> Result<()> {
    ensure!(
        (1..=SUT_MAX_CPUS).contains(&b.cpus),
        "a box has 1-16 CPUs, not {}",
        b.cpus
    );
    if sut_active() {
        sudo(&["systemctl", "stop", SUT_SLICE])?;
    }
    let mem = format!("{}M", b.mem_mib);
    sudo(&[
        "systemctl",
        "set-property",
        "--runtime",
        SUT_SLICE,
        &format!("AllowedCPUs={}", b.cpu_list()),
        &format!("MemoryMax={mem}"),
        "MemorySwapMax=0",
        &format!("MemoryLow={mem}"),
        "IOWeight=1000",
    ])?;
    sudo(&["systemctl", "start", SUT_SLICE])?;
    let cpus = fs::read_to_string(format!("{SUT_CGROUP}/cpuset.cpus")).unwrap_or_default();
    ensure!(
        cpus.trim() == b.cpu_list(),
        "sut.slice cpuset is {:?}, expected {}",
        cpus.trim(),
        b.cpu_list()
    );
    Ok(())
}

fn sut_active() -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", SUT_SLICE])
        .status()
        .is_ok_and(|s| s.success())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SutMemory {
    pub peak_bytes: u64,
    pub anon_bytes: u64,
    pub file_bytes: u64,
    pub stat: BTreeMap<String, u64>,
}

pub(crate) fn sut_memory() -> Result<SutMemory> {
    let peak = read_u64(&format!("{SUT_CGROUP}/memory.peak"))?;
    let stat = read_keyed(&format!("{SUT_CGROUP}/memory.stat"))?;
    Ok(SutMemory {
        peak_bytes: peak,
        anon_bytes: stat.get("anon").copied().unwrap_or(0),
        file_bytes: stat.get("file").copied().unwrap_or(0),
        stat,
    })
}

pub(crate) fn sut_oom_kills() -> u64 {
    read_keyed(&format!("{SUT_CGROUP}/memory.events"))
        .ok()
        .and_then(|m| m.get("oom_kill").copied())
        .unwrap_or(0)
}

fn read_u64(path: &str) -> Result<u64> {
    let s = fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    s.trim().parse().with_context(|| format!("parsing {path}"))
}

fn read_keyed(path: &str) -> Result<BTreeMap<String, u64>> {
    let s = fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    Ok(s.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(' ')?;
            Some((k.to_string(), v.trim().parse().ok()?))
        })
        .collect())
}

fn scoped(slice: &str, cpus: Option<&str>, program: &OsStr) -> Command {
    // SAFETY: getuid(2) and getgid(2) take no arguments and always succeed.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut c = Command::new("sudo");
    c.args(["-n", "systemd-run", "--scope", "--quiet", "--collect"])
        .arg(format!("--slice={slice}"));
    if let Some(cpus) = cpus {
        c.arg("-p").arg(format!("AllowedCPUs={cpus}"));
    }
    c.arg(format!("--uid={uid}"))
        .arg(format!("--gid={gid}"))
        .arg("--")
        .arg(program);
    c
}

pub(crate) fn load_command(program: &Path) -> Command {
    scoped("load.slice", Some(&load_cpu_list()), program.as_os_str())
}

pub(crate) fn sut_command(program: &Path) -> Command {
    scoped(SUT_SLICE, None, program.as_os_str())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Evicted {
    pub files: u64,
    pub bytes: u64,
}

pub(crate) fn evict(paths: &[PathBuf]) -> Result<Evicted> {
    let exe = std::env::current_exe()?;
    let out = Command::new("sudo")
        .arg("-n")
        .arg(exe)
        .arg("evict")
        .args(paths)
        .stdin(Stdio::null())
        .output()
        .context("running the evict helper")?;
    ensure!(
        out.status.success(),
        "evict failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    serde_json::from_slice(&out.stdout).context("parsing the evict helper's output")
}

pub(crate) fn evict_here(paths: &[PathBuf]) -> Result<Evicted> {
    let mut ev = Evicted::default();
    for p in paths {
        let meta = fs::metadata(p).with_context(|| format!("data path {}", p.display()))?;
        evict_walk(p, &meta, &mut ev)?;
    }
    Ok(ev)
}

fn evict_walk(p: &Path, meta: &fs::Metadata, ev: &mut Evicted) -> Result<()> {
    if meta.is_dir() {
        for entry in fs::read_dir(p).with_context(|| format!("listing {}", p.display()))? {
            let entry = entry?;
            let m = fs::symlink_metadata(entry.path())?;
            if m.is_dir() || m.is_file() {
                evict_walk(&entry.path(), &m, ev)?;
            }
        }
    } else if meta.is_file() {
        let f = fs::File::open(p).with_context(|| format!("opening {}", p.display()))?;
        // SAFETY: the fd belongs to `f`, which stays open for the whole call.
        let rc = unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        if rc != 0 {
            bail!("posix_fadvise on {}: errno {rc}", p.display());
        }
        ev.files += 1;
        ev.bytes += meta.size();
    }
    Ok(())
}

pub(crate) fn listening_ports() -> BTreeSet<u16> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| fs::read_to_string(p).ok())
        .flat_map(|t| parse_listening(&t))
        .collect()
}

fn parse_listening(table: &str) -> Vec<u16> {
    table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.get(3) != Some(&"0A") {
                return None;
            }
            let port = f.get(1)?.rsplit(':').next()?;
            u16::from_str_radix(port, 16).ok()
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CpuTicks {
    steal: u64,
    total: u64,
}

#[derive(Debug, Clone, Copy)]
enum Resource {
    Cpu,
    Io,
    Memory,
}

impl Resource {
    fn proc_name(self) -> &'static str {
        match self {
            Resource::Cpu => "cpu",
            Resource::Io => "io",
            Resource::Memory => "memory",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Pressure {
    some_us: u64,
    full_us: u64,
}

impl Pressure {
    fn since(self, before: Pressure) -> Pressure {
        Pressure {
            some_us: self.some_us.saturating_sub(before.some_us),
            full_us: self.full_us.saturating_sub(before.full_us),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct PressureByResource {
    cpu: Pressure,
    io: Pressure,
    memory: Pressure,
}

impl PressureByResource {
    fn from_fn(mut f: impl FnMut(Resource) -> Pressure) -> PressureByResource {
        PressureByResource {
            cpu: f(Resource::Cpu),
            io: f(Resource::Io),
            memory: f(Resource::Memory),
        }
    }
}

impl std::ops::Index<Resource> for PressureByResource {
    type Output = Pressure;

    fn index(&self, r: Resource) -> &Pressure {
        match r {
            Resource::Cpu => &self.cpu,
            Resource::Io => &self.io,
            Resource::Memory => &self.memory,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Sample {
    at: Instant,
    cpus: Vec<CpuTicks>,
    psi: PressureByResource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Noise {
    pub wall_s: f64,
    pub steal_frac: f64,
    pub psi_cpu_some_us: u64,
    pub psi_cpu_full_us: u64,
    pub psi_io_some_us: u64,
    pub psi_io_full_us: u64,
    pub psi_memory_some_us: u64,
    pub psi_memory_full_us: u64,
}

pub(crate) fn sample() -> Result<Sample> {
    let stat = fs::read_to_string("/proc/stat")?;
    let psi = PressureByResource::from_fn(|r| read_psi(r).unwrap_or_default());
    Ok(Sample {
        at: Instant::now(),
        cpus: parse_proc_stat(&stat),
        psi,
    })
}

fn parse_proc_stat(stat: &str) -> Vec<CpuTicks> {
    let mut cpus = Vec::new();
    for line in stat.lines() {
        let Some(rest) = line
            .strip_prefix("cpu")
            .filter(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let Some(Ok(n)) = fields.next().map(str::parse::<usize>) else {
            continue;
        };
        let v: Vec<u64> = fields.take(8).filter_map(|f| f.parse().ok()).collect();
        if v.len() < 8 {
            continue;
        }
        if cpus.len() <= n {
            cpus.resize(n + 1, CpuTicks::default());
        }
        cpus[n] = CpuTicks {
            steal: v[7],
            total: v.iter().sum(),
        };
    }
    cpus
}

fn read_psi(resource: Resource) -> Result<Pressure> {
    let s = fs::read_to_string(format!("/proc/pressure/{}", resource.proc_name()))?;
    Ok(parse_psi(&s))
}

fn parse_psi(s: &str) -> Pressure {
    let total = |kind: &str| {
        s.lines()
            .find(|l| l.starts_with(kind))
            .and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("total=")))
            .and_then(|t| t.parse().ok())
            .unwrap_or(0)
    };
    Pressure {
        some_us: total("some"),
        full_us: total("full"),
    }
}

pub(crate) fn noise(before: &Sample, after: &Sample, sut: BoxSize) -> Noise {
    let (mut steal, mut total) = (0u64, 0u64);
    for cpu in SUT_FIRST_CPU..SUT_FIRST_CPU + sut.cpus {
        let i = cpu as usize;
        if let (Some(a), Some(b)) = (before.cpus.get(i), after.cpus.get(i)) {
            steal += b.steal.saturating_sub(a.steal);
            total += b.total.saturating_sub(a.total);
        }
    }
    let d = |r: Resource| after.psi[r].since(before.psi[r]);
    let (cpu, io, memory) = (d(Resource::Cpu), d(Resource::Io), d(Resource::Memory));
    Noise {
        wall_s: after.at.duration_since(before.at).as_secs_f64(),
        steal_frac: if total == 0 {
            0.0
        } else {
            steal as f64 / total as f64
        },
        psi_cpu_some_us: cpu.some_us,
        psi_cpu_full_us: cpu.full_us,
        psi_io_some_us: io.some_us,
        psi_io_full_us: io.full_us,
        psi_memory_some_us: memory.some_us,
        psi_memory_full_us: memory.full_us,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    #[test]
    fn box_arguments() {
        assert_eq!(BoxSize::BIG.cpu_list(), "16-31");
        assert_eq!(
            BoxSize {
                cpus: 1,
                mem_mib: 256
            }
            .cpu_list(),
            "16"
        );
        assert_eq!(
            BoxSize {
                cpus: 4,
                mem_mib: 256
            }
            .cpu_list(),
            "16-19"
        );
        assert_eq!(BoxSize::BIG.label(), "16cpu-64GiB");
        assert_eq!(
            BoxSize {
                cpus: 2,
                mem_mib: 3000
            }
            .label(),
            "2cpu-3000MiB"
        );
    }

    #[test]
    fn load_generator_runs_on_cores_8_to_15_just_below_the_sut() {
        assert_eq!(load_cpu_list(), "8-15");
        assert_eq!(SUT_FIRST_CPU, 16);
    }

    #[test]
    fn steal_over_sut_cores_only() {
        let stat = |steal16: u64, steal0: u64, t: u64| {
            let mut s = String::from("cpu  1 2 3 4 5 6 7 8 0 0\n");
            for n in 0..32 {
                let steal = match n {
                    16 => steal16,
                    0 => steal0,
                    _ => 0,
                };
                let _ = writeln!(s, "cpu{n} {t} 0 0 {t} 0 0 0 {steal} 0 0");
            }
            s.push_str("intr 1 2 3\n");
            s
        };
        let a = Sample {
            at: Instant::now(),
            cpus: parse_proc_stat(&stat(0, 0, 100)),
            psi: PressureByResource::default(),
        };
        let b = Sample {
            at: Instant::now(),
            cpus: parse_proc_stat(&stat(10, 500, 150)),
            psi: PressureByResource::from_fn(|r| match r {
                Resource::Cpu => Pressure {
                    some_us: 10,
                    full_us: 5,
                },
                Resource::Io => Pressure::default(),
                Resource::Memory => Pressure {
                    some_us: 7,
                    full_us: 0,
                },
            }),
        };
        let one = BoxSize {
            cpus: 1,
            mem_mib: 1024,
        };
        let n = noise(&a, &b, one);
        assert!((n.steal_frac - 10.0 / 110.0).abs() < 1e-12);
        assert_eq!(
            (n.psi_cpu_some_us, n.psi_cpu_full_us, n.psi_memory_some_us),
            (10, 5, 7)
        );
        let n = noise(&a, &b, BoxSize::BIG);
        assert!(n.steal_frac < 0.01);
    }

    #[test]
    fn listening_ports_from_proc() {
        let t = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1 1 0 100 0 0 10 0
   1: 0100007F:1C24 0100007F:D3A2 01 00000000:00000000 00:00000000 00000000  1000        0 2 1 0 20 4 30 10 -1
   2: 00000000000000000000000001000000:2454 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 3 1 0 100 0 0 10 0
";
        assert_eq!(parse_listening(t), vec![8080, 9300]);
    }

    #[test]
    fn proc_stat_total_leaves_out_guest_time_already_in_user() {
        let stat = "cpu0 10 0 0 0 0 0 0 3 7 2\n";
        assert_eq!(
            parse_proc_stat(stat),
            vec![CpuTicks {
                steal: 3,
                total: 13
            }]
        );
    }

    #[test]
    fn proc_stat_skips_the_all_cpu_totals_line() {
        let stat =
            "cpu  9000 0 0 0 0 0 0 9 0 0\ncpu0 10 0 0 0 0 0 0 3 0 0\ncpu1 20 0 0 0 0 0 0 4 0 0\n";
        assert_eq!(
            parse_proc_stat(stat),
            vec![
                CpuTicks {
                    steal: 3,
                    total: 13
                },
                CpuTicks {
                    steal: 4,
                    total: 24
                }
            ]
        );
    }

    #[test]
    fn evict_does_not_follow_symlinks() {
        let root = std::env::temp_dir().join(format!("bench-evict-{}", std::process::id()));
        let data = root.join("data");
        let outside = root.join("outside");
        fs::create_dir_all(data.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(data.join("a"), b"12345").unwrap();
        fs::write(data.join("sub/c"), b"123").unwrap();
        fs::write(outside.join("b"), [0u8; 100]).unwrap();
        std::os::unix::fs::symlink(outside.join("b"), data.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, data.join("dirlink")).unwrap();
        let ev = evict_here(std::slice::from_ref(&data));
        fs::remove_dir_all(&root).unwrap();
        let ev = ev.unwrap();
        assert_eq!((ev.files, ev.bytes), (2, 8));
    }

    #[test]
    fn cleanup_can_run_twice() {
        let dir = Path::new("/nonexistent/bench-cleanup-test");
        register_engine(dir);
        cleanup();
        cleanup();
        let c = CLEANUP.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(!c.engines.iter().any(|d| d == dir));
    }

    #[test]
    fn psi_totals() {
        let s = "some avg10=0.52 avg60=0.87 avg300=0.36 total=744763219\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=12\n";
        assert_eq!(
            parse_psi(s),
            Pressure {
                some_us: 744_763_219,
                full_us: 12
            }
        );
        assert_eq!(
            parse_psi("some avg10=0.00 total=5\n"),
            Pressure {
                some_us: 5,
                full_us: 0
            }
        );
    }
}
