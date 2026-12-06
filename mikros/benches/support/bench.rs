//! Shared process isolation, measurements, and report output for Cargo benches.
#![allow(dead_code)]

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error,
    fmt::Display,
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub fn require(condition: bool, message: impl Into<String>) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(message.into().into())
    }
}

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

pub fn output(path: &Path) -> PathBuf {
    root().join(path)
}

pub fn unique_dir(parent: &Path, label: &str) -> Result<PathBuf> {
    let epoch = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = parent.join(format!("{label}-{epoch}-{}", std::process::id()));
    fs::create_dir_all(parent)?;
    fs::create_dir(&dir)?;
    Ok(dir)
}

pub fn write(path: &Path, text: &str) -> Result<()> {
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".bench-{}-{}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&temporary, text)?;
    fs::rename(&temporary, path)?;
    Ok(())
}

pub fn write_json(path: &Path, value: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    write(path, &text)
}

pub fn sha256(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut BufReader::new(File::open(path)?), &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

pub fn cpu(requested: Option<usize>, threads: usize) -> Result<Option<usize>> {
    require(threads > 0, "threads must be positive")?;
    if threads > 1 {
        require(requested.is_none(), "--cpu requires --threads 1")?;
        return Ok(None);
    }
    let allowed = allowed_cpus()?;
    let selected = requested.unwrap_or(allowed[0]);
    require(
        allowed.contains(&selected),
        format!("CPU {selected} is outside the allowed mask"),
    )?;
    Ok(Some(selected))
}

pub fn allowed_cpus() -> Result<Vec<usize>> {
    let status = fs::read_to_string("/proc/self/status")?;
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .ok_or("could not read Linux CPU affinity")?
        .trim();
    let mut allowed = Vec::new();
    for range in mask.split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        allowed.extend(first.parse::<usize>()?..=last.parse::<usize>()?);
    }
    require(!allowed.is_empty(), "no CPUs in affinity mask")?;
    Ok(allowed)
}

pub fn median(values: &[f64]) -> Result<f64> {
    require(
        !values.is_empty() && values.iter().all(|x| x.is_finite()),
        "invalid measurement series",
    )?;
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    Ok(if sorted.len() % 2 == 0 {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    })
}

pub fn stats(values: &[f64]) -> Result<Value> {
    Ok(json!({
        "median": median(values)?,
        "mean": values.iter().sum::<f64>() / values.len() as f64,
        "min": values.iter().copied().fold(f64::INFINITY, f64::min),
        "max": values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        "count": values.len(),
    }))
}

pub fn number(row: &Value, key: &str) -> Result<f64> {
    row[key]
        .as_f64()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .ok_or_else(|| format!("missing or invalid metric {key}").into())
}

pub fn proof_bytes(rows: &[Value]) -> Result<u64> {
    let size = rows
        .first()
        .and_then(|row| row["proof_bytes"].as_u64())
        .filter(|&size| size > 0)
        .ok_or("missing proof size")?;
    require(
        rows.iter()
            .all(|row| row["proof_bytes"].as_u64() == Some(size)),
        "proof sizes differ between samples",
    )?;
    Ok(size)
}

pub fn peak_rss(path: &Path) -> Result<u64> {
    let text = fs::read_to_string(path)?;
    let value = text
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Maximum resident set size (kbytes):")
        })
        .ok_or("GNU time did not report peak RSS")?
        .trim()
        .parse()?;
    require(value > 0, "invalid peak RSS")?;
    Ok(value)
}

pub fn parse_jsonl(text: &str) -> Result<Vec<Value>> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

pub struct Measurement {
    pub status: ExitStatus,
    pub records: Vec<Value>,
    pub rss_kib: Option<u64>,
}

pub struct RawMeasurement {
    pub status: ExitStatus,
    pub stdout: String,
    pub rss_kib: Option<u64>,
}

pub struct Run<'a> {
    pub directory: &'a Path,
    pub label: &'a str,
    pub cpu: Option<usize>,
    pub threads: usize,
    pub time_bin: Option<&'a Path>,
}

impl Run<'_> {
    pub fn path(&self, suffix: &str) -> PathBuf {
        self.directory.join(format!("{}.{suffix}", self.label))
    }

    pub fn command(&self, executable: &Path, args: &[String]) -> Command {
        let mut parts = Vec::<std::ffi::OsString>::new();
        if let Some(cpu) = self.cpu {
            parts.extend(["taskset".into(), "-c".into(), cpu.to_string().into()]);
        }
        if let Some(time_bin) = self.time_bin {
            parts.extend([
                time_bin.as_os_str().into(),
                "-v".into(),
                "-o".into(),
                self.path("resource.txt").into(),
            ]);
        }
        parts.push(executable.as_os_str().into());
        parts.extend(args.iter().map(std::ffi::OsString::from));
        let mut command = Command::new(&parts[0]);
        let threads = self.threads.to_string();
        for (key, _) in env::vars_os() {
            let name = key.to_string_lossy();
            if [
                "FLOCK_",
                "MIKROS_",
                "RAYON_",
                "LIG_",
                "E2E_",
                "ADDITIVE_FRI_",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
                || name == "LD_PRELOAD"
                || ["_TRACE", "_PCORES_ONLY", "_CENSUS"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
            {
                command.env_remove(key);
            }
        }
        command
            .args(&parts[1..])
            .current_dir(root())
            .env("LC_ALL", "C")
            .env("RAYON_NUM_THREADS", &threads)
            .env("FLOCK_VERIFY_THREADS", &threads)
            .env("FLOCK_PCS_PACKED_DIRECT", "1")
            .env("FLOCK_WP_UNINIT", "1");
        command
    }

    pub fn run(&self, command: Command) -> Result<Measurement> {
        let raw = self.run_raw(command)?;
        let records = parse_jsonl(&raw.stdout)
            .map_err(|err| format!("{} has invalid JSONL: {err}", self.path("jsonl").display()))?;
        Ok(Measurement {
            status: raw.status,
            records,
            rss_kib: raw.rss_kib,
        })
    }

    pub fn run_raw(&self, mut command: Command) -> Result<RawMeasurement> {
        fs::create_dir_all(self.directory)?;
        let stdout_path = self.path("jsonl");
        let stderr_path = self.path("stderr");
        let stdout = File::create(&stdout_path)?;
        let mut stderr = File::create(&stderr_path)?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("could not start {command:?}: {err}"))?;
        let reader = BufReader::new(child.stderr.take().unwrap());
        let label = self.label;
        let status = std::thread::scope(|scope| -> Result<ExitStatus> {
            let (send, recv) = std::sync::mpsc::channel();
            let relay = scope.spawn(move || {
                for line in reader.split(b'\n') {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            let start = std::time::Instant::now();
            loop {
                match recv.recv_timeout(Duration::from_secs(15)) {
                    Ok(Ok(line)) => {
                        stderr.write_all(&line)?;
                        stderr.write_all(b"\n")?;
                        eprintln!("[{label}] {}", String::from_utf8_lossy(&line));
                    }
                    Ok(Err(err)) => return Err(err.into()),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        eprintln!("[{label}] still running, {}s", start.elapsed().as_secs());
                    }
                }
            }
            relay.join().expect("worker stderr relay panicked");
            Ok(child.wait()?)
        })?;
        require(
            status.success(),
            format!("{label} failed ({status}); see {}", stderr_path.display()),
        )?;
        let rss_kib = self
            .time_bin
            .map(|_| peak_rss(&self.path("resource.txt")))
            .transpose()?;
        Ok(RawMeasurement {
            status,
            stdout: fs::read_to_string(stdout_path)?,
            rss_kib,
        })
    }
}

/// Values are consumed once, so invalid and duplicate options are reported
/// together rather than silently modifying a benchmark's configuration.
pub struct Args(Vec<String>);

impl Args {
    pub fn new(args: Vec<String>) -> Self {
        Self(args)
    }

    pub fn flag(&mut self, key: &str) -> bool {
        if let Some(index) = self.0.iter().position(|arg| arg == key) {
            self.0.remove(index);
            true
        } else {
            false
        }
    }

    pub fn optional<T>(&mut self, key: &str) -> Result<Option<T>>
    where
        T: FromStr,
        T::Err: Display,
    {
        let Some(index) = self.0.iter().position(|arg| {
            arg == key
                || arg
                    .strip_prefix(key)
                    .is_some_and(|tail| tail.starts_with('='))
        }) else {
            return Ok(None);
        };
        let argument = self.0.remove(index);
        let text = if let Some((_, value)) = argument.split_once('=') {
            value.to_owned()
        } else {
            require(
                self.0
                    .get(index)
                    .is_some_and(|value| !value.starts_with("--")),
                format!("{key} requires a value"),
            )?;
            self.0.remove(index)
        };
        let value = text
            .parse()
            .map_err(|err| format!("invalid {key} value {text}: {err}"))?;
        Ok(Some(value))
    }

    pub fn value<T>(&mut self, key: &str, default: T) -> Result<T>
    where
        T: FromStr,
        T::Err: Display,
    {
        Ok(self.optional(key)?.unwrap_or(default))
    }

    pub fn finish(self) -> Result<()> {
        require(
            self.0.is_empty(),
            format!("unexpected or duplicate options: {}", self.0.join(" ")),
        )
    }
}

pub fn print_log(path: &Path, text: &str) -> Result<()> {
    write(path, text)?;
    print!("{text}");
    println!("Log: {}", path.display());
    Ok(())
}
