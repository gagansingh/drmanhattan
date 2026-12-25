//! Machines that jobs drive themselves: a build box a script reaches over SSH, a device farm.
//!
//! A job that says `"on": "<machine>"` runs here and does its work there. It takes no slot
//! here and starts at once: the machine, or the script that reaches it, decides when it gets
//! one of the machine's slots, and the job says which with a `::slot N` line. drmanhattan sends
//! nothing there (that is a worker, see `workers`). It lists the machine beside this one, with
//! the runs on it and what its `stats` command last said.

use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{invalid, Result};
use crate::job::{CommandSpec, Record, State};
use crate::paths::Paths;
use crate::queue::{self, read_records, Shared};
use crate::settings::{load_config, MAX_SLOTS};
use crate::time::Timestamp;
use crate::workers::{is_worker_name, pool, read_live, run_contained, Live, WorkerConfig};

const ANSWER_LIMIT: Duration = Duration::from_secs(20);
/// With no run on it, a machine is asked this many times less often: asking may cost a call
/// to a cloud provider.
const IDLE_FACTOR: u32 = 20;
const MAX_NOTE_CHARS: usize = 120;

/// A machine as `config.json`'s `machines` lists it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MachineConfig {
    pub(crate) name: String,
    /// How many runs it takes at once.
    #[serde(default = "one")]
    pub(crate) slots: u32,
    /// A command run here that prints the machine's state as JSON (`Said`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stats: Option<CommandSpec>,
}

fn one() -> u32 {
    1
}

/// What a `stats` command prints. Fields it adds are ignored.
#[derive(Serialize, Deserialize, Debug, Default)]
struct Said {
    /// Whether it is up.
    online: Option<bool>,
    /// Its state in a few words: `off; the next run starts it`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_pct: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    load: Option<[f64; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ncpu: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory: Option<Memory>,
}

/// As this machine's own readings have it; sizes in bytes.
#[derive(Serialize, Deserialize, Debug)]
struct Memory {
    total: f64,
    used: f64,
    #[serde(default)]
    swap_used: f64,
    #[serde(default)]
    swap_total: f64,
    /// `normal`, `warn` or `critical`.
    #[serde(default)]
    pressure: Option<String>,
}

/// Checks the machines; they share their names with the workers, whose own check is done.
pub(crate) fn validate(machines: &[MachineConfig], workers: &[WorkerConfig]) -> Result<()> {
    for (i, m) in machines.iter().enumerate() {
        if !is_worker_name(&m.name) || m.name == "local" {
            return invalid(format!(
                "machine name {:?} may hold only letters, digits, '.', '_' and '-', and not be \"local\"",
                m.name
            ));
        }
        if machines[..i].iter().any(|o| o.name == m.name) || workers.iter().any(|w| w.name == m.name) {
            return invalid(format!("two machines are named {}", m.name));
        }
        if m.slots == 0 || m.slots > MAX_SLOTS {
            return invalid(format!("machine {}: slots must be from 1 to {MAX_SLOTS}", m.name));
        }
        if let Some(stats) = &m.stats {
            stats.argv(&format!("machine {}: stats", m.name))?;
        }
    }
    Ok(())
}

/// Starts the thread that asks each machine for its state: every `every` while a run is on
/// it, and `IDLE_FACTOR` times less often otherwise. Machines added later are picked up.
pub(crate) fn start_poller(shared: Shared, paths: Paths, every: Duration) {
    let _ = std::thread::Builder::new().name("machines".into()).spawn(move || {
        let mut asked: HashMap<String, Instant> = HashMap::new();
        loop {
            let machines = load_config(&paths).map(|c| c.machines).unwrap_or_default();
            let busy: Vec<String> = {
                let q = queue::lock(&shared);
                q.records(State::Running).filter_map(|r| r.job.on.clone()).collect()
            };
            let mut asks = Vec::new();
            for m in machines {
                let wait = if busy.contains(&m.name) { Duration::ZERO } else { every * IDLE_FACTOR };
                if asked.get(&m.name).is_some_and(|at| at.elapsed() < wait) {
                    continue;
                }
                asked.insert(m.name.clone(), Instant::now());
                let paths = paths.clone();
                // One thread each, so one that hangs does not hold up the others.
                asks.push(std::thread::spawn(move || ask(&paths, &m)));
            }
            for ask in asks {
                let _ = ask.join();
            }
            std::thread::sleep(every);
        }
    });
}

fn ask(paths: &Paths, m: &MachineConfig) {
    let Some(argv) = m.stats.as_ref().and_then(|s| s.argv("stats").ok()) else { return };
    let mut command = Command::new(&argv[0]);
    let base = crate::shell_env::vars();
    command.args(&argv[1..]).envs(base.vars.iter().map(|(k, v)| (k, v)));
    let out = run_contained(command, ANSWER_LIMIT);
    let said = if out.code == 0 {
        serde_json::from_str(out.stdout.trim()).map_err(|e| e.to_string())
    } else {
        Err(out.first_line())
    };
    let mut said: Said =
        said.unwrap_or_else(|why| Said { note: Some(format!("no readings: {why}")), ..Said::default() });
    said.note = said.note.map(|n| n.trim().chars().take(MAX_NOTE_CHARS).collect()).filter(|n: &String| !n.is_empty());
    pool().reported(paths, &m.name, said.online, serde_json::to_value(&said).unwrap_or_default());
}

/// The `note` a machine's `stats` last gave.
pub(crate) fn note(live: &Live) -> Option<String> {
    live.stats.as_ref()?["note"].as_str().map(String::from)
}

/// The configured machines, then any a run names that `config.json` does not, with no slots. A
/// run may name a worker, which is listed as one.
pub(crate) fn listed<'a>(
    configured: Vec<MachineConfig>,
    workers: &[WorkerConfig],
    running: impl Iterator<Item = &'a Record>,
) -> Vec<MachineConfig> {
    let mut all = configured;
    for name in running.filter_map(|r| r.job.on.as_ref()) {
        if !all.iter().any(|m| &m.name == name) && !workers.iter().any(|w| &w.name == name) {
            all.push(MachineConfig { name: name.clone(), slots: 0, stats: None });
        }
    }
    all
}

/// A machine as `drmanhattan status` shows it.
#[derive(Serialize)]
struct MachineDoc {
    name: String,
    /// `free`, `busy`, `off`, or `unknown` when it has not said.
    state: &'static str,
    online: Option<bool>,
    capacity: u32,
    /// Runs in its slots, and runs waiting for one.
    running: usize,
    waiting: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked_at: Option<Timestamp>,
}

pub(crate) fn docs(paths: &Paths) -> Result<Vec<serde_json::Value>> {
    let records = read_records(paths);
    let running = || records.iter().filter(|r| r.state == State::Running);
    let doc = |m: MachineConfig| {
        let live = read_live(paths, &m.name);
        let on = |r: &&Record| r.job.on.as_deref() == Some(&m.name);
        let held = running().filter(on).filter(|r| r.slot.is_some()).count();
        MachineDoc {
            state: match live.online {
                _ if held > 0 && held >= m.slots as usize => "busy",
                _ if held > 0 => "free",
                Some(true) => "free",
                Some(false) => "off",
                None => "unknown",
            },
            online: live.online,
            capacity: m.slots,
            running: held,
            waiting: running().filter(on).count() - held,
            note: note(&live),
            checked_at: live.checked_at,
            name: m.name,
        }
    };
    let config = load_config(paths)?;
    let machines = listed(config.machines, &config.workers, running());
    Ok(machines.into_iter().map(|m| serde_json::to_value(doc(m)).unwrap_or_default()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_are_checked_and_share_names_with_workers() {
        let machine = |text: &str| -> MachineConfig { serde_json::from_str(text).unwrap() };
        let worker: WorkerConfig = serde_json::from_str(r#"{"ssh": "air", "name": "air"}"#).unwrap();
        let ok = machine(r#"{"name": "box", "stats": ["box", "readings"]}"#);
        assert_eq!(ok.slots, 1);
        validate(std::slice::from_ref(&ok), std::slice::from_ref(&worker)).unwrap();
        for bad in [
            r#"{"name": "air"}"#,
            r#"{"name": "local"}"#,
            r#"{"name": "a b"}"#,
            r#"{"name": "x", "slots": 0}"#,
            r#"{"name": "x", "stats": []}"#,
        ] {
            assert!(validate(&[machine(bad)], std::slice::from_ref(&worker)).is_err(), "{bad}");
        }
        assert!(validate(&[ok.clone(), ok], &[]).is_err(), "each name once");
    }
}
