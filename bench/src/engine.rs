use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer::Format;
use crate::geo::{coords_at, encode_component};
use crate::host::{self, BoxSize};

pub(crate) const NAMES: [&str; 3] = ["og", "photon", "pelias"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EngineToml {
    pub name: String,
    pub port: u16,
    pub forward: String,
    pub reverse: String,
    pub coords: String,
    pub answers: Format,
    pub data: Vec<PathBuf>,
    #[serde(default)]
    pub images: Vec<String>,
}

pub(crate) struct Engine {
    pub spec: EngineToml,
    pub dir: PathBuf,
    pub toml: String,
    ports_before_up: Mutex<Option<BTreeSet<u16>>>,
}

const PORT_WAIT: Duration = Duration::from_secs(60);

fn wait_until(limit: Duration, mut ok: impl FnMut() -> bool) -> Result<()> {
    let t0 = Instant::now();
    while !ok() {
        if t0.elapsed() > limit {
            bail!("still waiting after {}s", limit.as_secs());
        }
        sleep(Duration::from_millis(200));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeExit {
    Sized,
    NotConfigurable,
    UsageError,
}

impl SizeExit {
    fn from_code(code: Option<i32>) -> Option<SizeExit> {
        match code {
            Some(0) => Some(SizeExit::Sized),
            Some(1) => Some(SizeExit::NotConfigurable),
            Some(2) => Some(SizeExit::UsageError),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct NotConfigurable(pub String);

#[derive(Debug)]
pub(crate) struct Abort(pub String);

impl std::fmt::Display for NotConfigurable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not configurable: {}", self.0)
    }
}

impl std::fmt::Display for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotConfigurable {}
impl std::error::Error for Abort {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Image {
    pub reference: String,
    pub id: String,
    pub repo_digests: Vec<String>,
    pub bytes: u64,
}

impl Engine {
    pub(crate) fn load(bench_dir: &Path, name: &str) -> Result<Engine> {
        let dir = bench_dir.join("engines").join(name);
        let path = dir.join("engine.toml");
        let toml = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let spec: EngineToml =
            toml::from_str(&toml).with_context(|| format!("parsing {}", path.display()))?;
        ensure!(
            spec.name == name,
            "{} names itself {:?}",
            path.display(),
            spec.name
        );
        for f in ["compose.yml", "size.sh"] {
            ensure!(dir.join(f).is_file(), "{} has no {f}", dir.display());
        }
        ensure!(spec.forward.contains("{q}"), "{name}: forward has no {{q}}");
        ensure!(
            spec.reverse.contains("{lat}") && spec.reverse.contains("{lon}"),
            "{name}: reverse needs {{lat}} and {{lon}}"
        );
        Ok(Engine {
            spec,
            dir,
            toml,
            ports_before_up: Mutex::new(None),
        })
    }

    pub(crate) fn forward_url(&self, q: &str) -> String {
        render(
            self.spec.port,
            &self.spec.forward,
            &[("{q}", &encode_component(q))],
        )
    }

    pub(crate) fn reverse_url(&self, lat: f64, lon: f64) -> String {
        self.reverse_url_on(self.spec.port, lat, lon)
    }

    pub(crate) fn reverse_url_on(&self, port: u16, lat: f64, lon: f64) -> String {
        render(
            port,
            &self.spec.reverse,
            &[("{lat}", &lat.to_string()), ("{lon}", &lon.to_string())],
        )
    }

    pub(crate) fn size(&self, b: BoxSize) -> Result<()> {
        let out = Command::new("bash")
            .arg("size.sh")
            .arg(b.cpus.to_string())
            .arg(b.mem_mib.to_string())
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .output()
            .context("running size.sh")?;
        let what = format!(
            "{}/size.sh {} {}: {}",
            self.spec.name,
            b.cpus,
            b.mem_mib,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        match SizeExit::from_code(out.status.code()) {
            Some(SizeExit::Sized) => Ok(()),
            Some(SizeExit::NotConfigurable) => Err(NotConfigurable(what).into()),
            Some(SizeExit::UsageError) => Err(Abort(format!("usage error from {what}")).into()),
            None => bail!("{what} ({})", out.status),
        }
    }

    pub(crate) fn up(&self) -> Result<()> {
        wait_until(PORT_WAIT, || {
            !host::listening_ports().contains(&self.spec.port)
        })
        .with_context(|| {
            format!(
                "port {} is still in use before starting {}",
                self.spec.port, self.spec.name
            )
        })?;
        *self
            .ports_before_up
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(host::listening_ports());
        host::register_engine(&self.dir);
        compose(&self.dir, &["up", "-d", "--quiet-pull"])
    }

    pub(crate) fn down(&self) -> Result<()> {
        compose_down(&self.dir)?;
        host::unregister_engine(&self.dir);
        let ports_before_up = self
            .ports_before_up
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(before) = ports_before_up {
            wait_until(PORT_WAIT, || self.containers().is_ok_and(|c| c.is_empty())).with_context(
                || {
                    format!(
                        "{}: containers still present after compose down",
                        self.spec.name
                    )
                },
            )?;
            let opened = || -> Vec<u16> {
                host::listening_ports()
                    .difference(&before)
                    .copied()
                    .collect()
            };
            if wait_until(PORT_WAIT, || opened().is_empty()).is_err() {
                bail!(
                    "{}: ports still listening after compose down: {:?}",
                    self.spec.name,
                    opened()
                );
            }
        }
        Ok(())
    }

    fn containers(&self) -> Result<Vec<String>> {
        if !self.dir.join(".env").exists() {
            return Ok(Vec::new());
        }
        let out = Command::new("docker")
            .args([
                "compose",
                "--env-file",
                ".env",
                "-f",
                "compose.yml",
                "ps",
                "-a",
                "-q",
            ])
            .current_dir(&self.dir)
            .output()?;
        ensure!(out.status.success(), "docker compose ps failed");
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect())
    }

    pub(crate) fn wait_ready(
        &self,
        http: &ureq::Agent,
        url: &str,
        t0: Instant,
        timeout: Duration,
    ) -> Result<()> {
        let mut last_check = Instant::now();
        loop {
            if let Ok((200, Some(_))) = probe(http, url, &self.spec.coords) {
                return Ok(());
            }
            if t0.elapsed() > timeout {
                bail!(
                    "{} gave no correct answer within {}s",
                    self.spec.name,
                    timeout.as_secs()
                );
            }
            if last_check.elapsed() > Duration::from_secs(2) {
                last_check = Instant::now();
                let ooms = host::sut_oom_kills();
                ensure!(
                    ooms == 0,
                    "{}: {ooms} OOM kill(s) while starting",
                    self.spec.name
                );
                let dead = self.dead_services()?;
                ensure!(
                    dead.is_empty(),
                    "{}: service(s) stopped while starting: {}",
                    self.spec.name,
                    dead.join(", ")
                );
            }
            sleep(Duration::from_millis(100));
        }
    }

    fn dead_services(&self) -> Result<Vec<String>> {
        let out = Command::new("docker")
            .args([
                "compose",
                "--env-file",
                ".env",
                "-f",
                "compose.yml",
                "ps",
                "-a",
            ])
            .args(["--format", "{{.Service}} {{.State}} {{.ExitCode}}"])
            .current_dir(&self.dir)
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout);
        Ok(text
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                let bad = match f.as_slice() {
                    [_, "restarting" | "dead", ..] => true,
                    [_, "exited", code] => *code != "0",
                    _ => false,
                };
                bad.then(|| l.to_string())
            })
            .collect())
    }

    pub(crate) fn data_bytes(&self) -> Result<u64> {
        let out = Command::new("sudo")
            .args(["-n", "du", "-s", "-b", "-c"])
            .args(&self.spec.data)
            .stdin(Stdio::null())
            .output()?;
        ensure!(
            out.status.success(),
            "du failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let total = text
            .lines()
            .last()
            .and_then(|l| l.split_whitespace().next());
        total
            .and_then(|t| t.parse().ok())
            .context("parsing du output")
    }

    pub(crate) fn images(&self) -> Result<Vec<Image>> {
        self.spec.images.iter().map(|r| inspect_image(r)).collect()
    }
}

fn render(port: u16, template: &str, vars: &[(&str, &str)]) -> String {
    let mut path = template.to_string();
    for (k, v) in vars {
        path = path.replace(k, v);
    }
    format!("http://127.0.0.1:{port}{path}")
}

pub(crate) fn get_json(http: &ureq::Agent, url: &str) -> Result<(u16, Option<Value>)> {
    let mut resp = http.get(url).call()?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string()?;
    Ok((status, serde_json::from_str(&body).ok()))
}

pub(crate) fn probe(
    http: &ureq::Agent,
    url: &str,
    pointer: &str,
) -> Result<(u16, Option<(f64, f64)>)> {
    let (status, body) = get_json(http, url)?;
    Ok((status, body.and_then(|v| coords_at(&v, pointer))))
}

fn compose(dir: &Path, args: &[&str]) -> Result<()> {
    let st = Command::new("docker")
        .args(["compose", "--env-file", ".env", "-f", "compose.yml"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .status()
        .context("running docker compose")?;
    ensure!(
        st.success(),
        "docker compose {} in {} failed",
        args.join(" "),
        dir.display()
    );
    Ok(())
}

pub(crate) fn compose_down(dir: &Path) -> Result<()> {
    if !dir.join(".env").exists() {
        return Ok(());
    }
    compose(dir, &["down"])
}

fn inspect_image(reference: &str) -> Result<Image> {
    let out = Command::new("docker")
        .args([
            "image",
            "inspect",
            "--format",
            "{{.Id}}|{{json .RepoDigests}}|{{.Size}}",
            reference,
        ])
        .output()?;
    ensure!(
        out.status.success(),
        "docker image inspect {reference}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts = text.trim().splitn(3, '|');
    let id = parts.next().unwrap_or_default().to_string();
    let repo_digests = serde_json::from_str(parts.next().unwrap_or("[]")).unwrap_or_default();
    let bytes = parts
        .next()
        .and_then(|s| s.parse().ok())
        .context("image size")?;
    Ok(Image {
        reference: reference.to_string(),
        id,
        repo_digests,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn og() -> Engine {
        let toml = r#"
            name = "og"
            port = 7100
            forward = "/geocode?q={q}&limit=1"
            reverse = "/reverse?lat={lat}&lon={lon}"
            coords = "/features/0/geometry/coordinates"
            answers = "og"
            data = ["/srv/og"]
            images = ["og@sha256:abc"]
        "#;
        Engine {
            spec: toml::from_str(toml).unwrap(),
            dir: PathBuf::new(),
            toml: toml.into(),
            ports_before_up: Mutex::new(None),
        }
    }

    fn size_with_exit(code: i32) -> Result<()> {
        let dir = std::env::temp_dir().join(format!("bench-size-{}-{code}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("size.sh"), format!("echo why >&2\nexit {code}\n")).unwrap();
        let mut e = og();
        e.dir = dir.clone();
        let r = e.size(BoxSize::BIG);
        std::fs::remove_dir_all(&dir).unwrap();
        r
    }

    #[test]
    fn size_sh_exit_0_means_sized() {
        size_with_exit(0).unwrap();
    }

    #[test]
    fn size_sh_exit_1_means_not_configurable_for_the_box() {
        let e = size_with_exit(1).unwrap_err();
        assert!(e.is::<NotConfigurable>(), "{e:#}");
        assert_eq!(e.to_string(), "not configurable: og/size.sh 16 65536: why");
    }

    #[test]
    fn size_sh_exit_2_is_a_usage_error_that_aborts_the_run() {
        let e = size_with_exit(2).unwrap_err();
        assert!(e.is::<Abort>(), "{e:#}");
        assert_eq!(e.to_string(), "usage error from og/size.sh 16 65536: why");
    }

    #[test]
    fn size_sh_any_other_exit_is_a_plain_error() {
        let e = size_with_exit(3).unwrap_err();
        assert!(!e.is::<NotConfigurable>() && !e.is::<Abort>(), "{e:#}");
    }

    #[test]
    fn renders_forward_and_reverse_urls() {
        let e = og();
        assert_eq!(
            e.forward_url("Damrak 1, Amsterdam"),
            "http://127.0.0.1:7100/geocode?q=Damrak%201%2C%20Amsterdam&limit=1"
        );
        assert_eq!(
            e.reverse_url(52.3731, 4.8926),
            "http://127.0.0.1:7100/reverse?lat=52.3731&lon=4.8926"
        );
        assert_eq!(
            e.reverse_url(52.0, -0.1234567),
            "http://127.0.0.1:7100/reverse?lat=52&lon=-0.1234567"
        );
    }
}
