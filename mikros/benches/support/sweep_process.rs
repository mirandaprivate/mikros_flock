//! Process-group and live-memory management shared by the two bitwidth sweeps.

use crate::bench::{self, Result};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const KIB_PER_GIB: f64 = (1u64 << 20) as f64;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

/// SIGINT/SIGTERM let the driver stop and reap its private worker group.
pub struct Interrupts {
    #[cfg(target_os = "linux")]
    previous: [libc::sighandler_t; 2],
}

impl Interrupts {
    pub fn new() -> Result<Self> {
        INTERRUPTED.store(false, Ordering::Relaxed);
        #[cfg(target_os = "linux")]
        {
            // SAFETY: the handler only stores to a lock-free atomic. The
            // previous dispositions are restored when this sweep returns.
            let previous = unsafe {
                [
                    libc::signal(libc::SIGINT, interrupt as *const () as libc::sighandler_t),
                    libc::signal(libc::SIGTERM, interrupt as *const () as libc::sighandler_t),
                ]
            };
            let guard = Self { previous };
            bench::require(
                !previous.contains(&libc::SIG_ERR),
                "could not install signal handlers",
            )?;
            Ok(guard)
        }
        #[cfg(not(target_os = "linux"))]
        Err("guarded bitwidth benchmarks require Linux".into())
    }
}

impl Drop for Interrupts {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        for (signal, previous) in [libc::SIGINT, libc::SIGTERM].into_iter().zip(self.previous) {
            if previous != libc::SIG_ERR {
                // SAFETY: restore the disposition returned by libc::signal.
                unsafe { libc::signal(signal, previous) };
            }
        }
    }
}

fn proc_kib(text: &str, key: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()
        .map(|n| n as f64)
}

pub fn available_gib() -> Result<f64> {
    let text = fs::read_to_string("/proc/meminfo")?;
    Ok(proc_kib(&text, "MemAvailable:").ok_or("missing Linux MemAvailable")? / KIB_PER_GIB)
}

fn owned_rss_gib(root_pid: u32) -> f64 {
    let mut pending = vec![root_pid];
    let mut seen = HashSet::new();
    let mut total = 0.0;
    while let Some(pid) = pending.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/status")) {
            total += proc_kib(&text, "VmRSS:").unwrap_or(0.0);
        }
        if let Ok(children) = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) {
            pending.extend(
                children
                    .split_whitespace()
                    .filter_map(|pid| pid.parse::<u32>().ok()),
            );
        }
    }
    total / KIB_PER_GIB
}

pub fn process_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

pub fn raw_hashes(directory: &Path) -> Result<BTreeMap<String, String>> {
    fs::read_dir(directory)?
        .map(|entry| {
            let entry = entry?;
            bench::require(
                entry.file_type()?.is_file(),
                "unexpected raw artifact entry",
            )?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "invalid raw artifact name")?;
            Ok((name, bench::sha256(&entry.path())?))
        })
        .collect()
}

pub fn read_measurement(directory: &Path) -> Result<(Vec<Value>, u64)> {
    let resource = fs::read_to_string(directory.join("resource.txt"))?;
    bench::require(
        resource
            .lines()
            .any(|line| line.trim_start() == "Exit status: 0"),
        "GNU time did not record a successful exit",
    )?;
    let rss = resource
        .lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix("Maximum resident set size (kbytes):")
        })
        .ok_or("GNU time did not report peak RSS")?
        .trim()
        .parse::<u64>()?;
    bench::require(rss > 0, "GNU time returned zero RSS")?;
    let records = fs::read_to_string(directory.join("stdout.txt"))?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    Ok((records, rss))
}

pub fn worker_environment(threads: usize) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("RAYON_NUM_THREADS".into(), threads.to_string()),
        ("FLOCK_VERIFY_THREADS".into(), threads.to_string()),
        ("FLOCK_PCS_PACKED_DIRECT".into(), "1".into()),
        ("FLOCK_WP_UNINIT".into(), "1".into()),
        ("LC_ALL".into(), "C".into()),
    ])
}

fn clean_environment(command: &mut Command, threads: usize) {
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        let prefixes = [
            "FLOCK_",
            "MIKROS_",
            "RAYON_",
            "LIG_",
            "E2E_",
            "ADDITIVE_FRI_",
        ];
        let suffixes = ["_TRACE", "_PCORES_ONLY", "_CENSUS"];
        if name == "LD_PRELOAD"
            || prefixes.iter().any(|prefix| name.starts_with(prefix))
            || suffixes.iter().any(|suffix| name.ends_with(suffix))
        {
            command.env_remove(&key);
        }
    }
    command.envs(worker_environment(threads));
}

#[derive(Clone, Copy)]
pub struct Guard {
    pub reserve_gib: f64,
    pub limit_gib: Option<f64>,
    pub poll: Duration,
}

#[derive(Serialize)]
pub struct Outcome {
    pub exit_code: Option<i32>,
    pub guarded: bool,
    pub guard_reason: Option<&'static str>,
    pub interrupted: bool,
    pub maximum_owned_rss_gib: f64,
    pub minimum_available_gib: f64,
    pub elapsed_seconds: f64,
}

struct PrivateWorker {
    child: Child,
    reaped: bool,
}

impl PrivateWorker {
    fn signal(&self, signal: i32) {
        if !self.reaped {
            #[cfg(target_os = "linux")]
            {
                // SAFETY: process_group(0) below creates this private group.
                // We retain the unreaped child so its PID cannot be reused.
                unsafe { libc::kill(-(self.child.id() as i32), signal) };
            }
            #[cfg(not(target_os = "linux"))]
            let _ = signal;
        }
    }

    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        let status = self.child.try_wait()?;
        self.reaped = status.is_some();
        Ok(status)
    }
}

impl Drop for PrivateWorker {
    fn drop(&mut self) {
        if !self.reaped {
            #[cfg(target_os = "linux")]
            self.signal(libc::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

fn relay(
    stream: impl Read + Send + 'static,
    file: File,
    label: String,
    is_stderr: bool,
) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || {
        let mut stream = BufReader::new(stream);
        let mut file = io::BufWriter::new(file);
        let mut line = Vec::new();
        while stream.read_until(b'\n', &mut line)? != 0 {
            file.write_all(&line)?;
            file.flush()?;
            if is_stderr {
                eprintln!("[{label}] {}", String::from_utf8_lossy(&line).trim_end());
            } else if let Ok(row) = serde_json::from_slice::<Value>(&line) {
                if row["type"] == "sample" {
                    let kind = if row["warmup"] == true {
                        "warmup"
                    } else {
                        "sample"
                    };
                    let index = row["repetition"].as_u64().unwrap_or(0) + 1;
                    let prover = row["times"]["prover_ms"].as_f64().unwrap_or(f64::NAN);
                    let verifier = row["verify_ms"].as_f64().unwrap_or(f64::NAN);
                    eprintln!(
                        "[{label}] {kind} {index} prover={prover:.3} ms verifier={verifier:.3} ms proof={} B",
                        row["proof_bytes"]
                    );
                }
            }
            line.clear();
        }
        Ok(())
    })
}

pub struct CaseRun<'a> {
    pub directory: &'a Path,
    pub label: &'a str,
    pub cpu: Option<usize>,
    pub threads: usize,
    pub time_bin: &'a Path,
    pub guard: Guard,
}

impl CaseRun<'_> {
    pub fn run(
        self,
        executable: &Path,
        args: &[String],
        on_start: impl FnOnce(u32) -> Result<()>,
    ) -> Result<Outcome> {
        let Self {
            directory,
            label,
            cpu,
            threads,
            time_bin,
            guard,
        } = self;
        let command_parts = [
            time_bin.to_string_lossy().into_owned(),
            "-v".into(),
            "-o".into(),
            directory
                .join("resource.txt")
                .to_string_lossy()
                .into_owned(),
            executable.to_string_lossy().into_owned(),
        ];
        let mut argv = cpu.map_or_else(Vec::new, |cpu| {
            vec!["taskset".into(), "-c".into(), cpu.to_string()]
        });
        argv.extend(command_parts);
        argv.extend_from_slice(args);
        bench::write_json(&directory.join("command.json"), &json!(argv))?;
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(bench::root())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        clean_environment(&mut command, threads);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut outcome = Outcome {
            exit_code: None,
            guarded: false,
            guard_reason: None,
            interrupted: false,
            maximum_owned_rss_gib: 0.0,
            minimum_available_gib: available_gib()?,
            elapsed_seconds: 0.0,
        };
        if outcome.minimum_available_gib < guard.reserve_gib {
            outcome.guarded = true;
            outcome.guard_reason = Some("host reserve before launch");
            return Ok(outcome);
        }
        let stdout = File::create(directory.join("stdout.txt"))?;
        let stderr = File::create(directory.join("stderr.txt"))?;
        let mut memory = io::BufWriter::new(File::create(directory.join("memory.jsonl"))?);
        let mut worker = PrivateWorker {
            child: command.spawn()?,
            reaped: false,
        };
        let pid = worker.child.id();
        on_start(pid)?;
        let out = relay(
            worker.child.stdout.take().ok_or("missing child stdout")?,
            stdout,
            label.into(),
            false,
        );
        let err = relay(
            worker.child.stderr.take().ok_or("missing child stderr")?,
            stderr,
            label.into(),
            true,
        );
        let start = Instant::now();
        let mut next_poll = start;
        let mut next_heartbeat = start + Duration::from_secs(15);
        let mut stop_started: Option<Instant> = None;
        loop {
            if let Some(status) = worker.try_wait()? {
                outcome.exit_code = status.code();
                break;
            }
            let now = Instant::now();
            if now >= next_poll {
                let avail = available_gib()?;
                let resident = owned_rss_gib(pid);
                outcome.minimum_available_gib = outcome.minimum_available_gib.min(avail);
                outcome.maximum_owned_rss_gib = outcome.maximum_owned_rss_gib.max(resident);
                writeln!(
                    memory,
                    "{}",
                    json!({"elapsed_seconds": start.elapsed().as_secs_f64(), "available_gib": avail, "owned_rss_gib": resident})
                )?;
                memory.flush()?;
                next_poll = now + guard.poll;
                if stop_started.is_none() {
                    let reason = if avail < guard.reserve_gib {
                        Some("host reserve")
                    } else if guard.limit_gib.is_some_and(|limit| resident > limit) {
                        Some("worker memory budget")
                    } else {
                        None
                    };
                    if let Some(reason) = reason {
                        outcome.guarded = true;
                        outcome.guard_reason = Some(reason);
                        eprintln!("[{label}] {reason} reached. Stopping worker group.");
                    }
                }
            }
            outcome.interrupted |= interrupted();
            #[cfg(target_os = "linux")]
            if let Some(stopped) = stop_started {
                if now.duration_since(stopped) >= Duration::from_secs(2) {
                    worker.signal(libc::SIGKILL);
                }
            } else if outcome.guarded || outcome.interrupted {
                worker.signal(libc::SIGTERM);
                stop_started = Some(now);
            }
            if now >= next_heartbeat {
                eprintln!(
                    "[{label}] running {:.0}s; owned RSS {:.2} GiB; available at least {:.2} GiB",
                    start.elapsed().as_secs_f64(),
                    outcome.maximum_owned_rss_gib,
                    outcome.minimum_available_gib
                );
                next_heartbeat = now + Duration::from_secs(15);
            }
            thread::sleep(guard.poll.min(Duration::from_millis(100)));
        }
        out.join().map_err(|_| "stdout logger panicked")??;
        err.join().map_err(|_| "stderr logger panicked")??;
        outcome.elapsed_seconds = start.elapsed().as_secs_f64();
        Ok(outcome)
    }
}

pub fn lock_output(directory: &Path) -> Result<File> {
    let path: PathBuf = directory.join(".runner.lock");
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock.try_lock()?;
    Ok(lock)
}
