//! Jobs `on` a machine they reach themselves: no slot here, listed under that machine.

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use common::{wait_for, Daemon};
use serde_json::{json, Value};

const T: Duration = Duration::from_secs(30);

/// A daemon that lists the machine `box` with two slots, whose state is what `said` in the
/// queue's root directory holds, or a failure while there is none.
fn start(extra: &[(&str, &str)]) -> Daemon {
    // No worker answers here.
    let mut env = vec![("DRMANHATTAN_WORKER_POLL_SECONDS", "0.2"), ("DRMANHATTAN_SSH", "/usr/bin/false")];
    env.extend_from_slice(extra);
    Daemon::start_with(&env, |root| {
        let stats = json!(["/bin/sh", "-c", "echo asked >> \"$0/asked\"; cat \"$0/said\"", root]);
        let config = json!({"workers": [{"name": "air", "ssh": "air"}], "machines": [{"name": "box", "slots": 2, "stats": stats}]});
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data/config.json"), config.to_string()).unwrap();
        common::bin()
    })
}

/// What the machine says of itself from now on.
fn says(root: &Path, state: Value) {
    fs::write(root.join("said.new"), state.to_string()).unwrap();
    fs::rename(root.join("said.new"), root.join("said")).unwrap();
}

fn on(d: &Daemon, machine: &str, command: &str) -> Value {
    let mut job = d.job(command);
    job["on"] = json!(machine);
    job
}

/// The dashboard's machine of this name, once it is as wanted.
fn machine(d: &Daemon, name: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    wait_for(T, || {
        let found = d.api_state()["machines"].as_array()?.iter().find(|m| m["name"] == name)?.clone();
        wanted(&found).then_some(found)
    })
    .unwrap_or_else(|| panic!("{name} is not as wanted: {}\n{}", d.api_state()["machines"], d.daemon_log()))
}

#[test]
fn a_run_on_a_machine_takes_no_slot_here_and_shows_the_one_it_has_there() {
    let d = start(&[]);
    says(&d.root, json!({"online": false, "note": "off; the next run starts it"}));
    d.submit("blocker", d.job("sleep 60 & wait"));
    d.wait_state("blocker", "running", T);
    d.submit("away", on(&d, "box", "echo \"slot=$DRMANHATTAN_SLOT\"; until [ -e go ]; do sleep 0.05; done; echo '::slot 2'; until [ -e end ]; do sleep 0.05; done"));
    let s = d.wait_state("away", "running", T);
    assert!(s["slot"].is_null() && s["machine"].is_null() && s["on"] == "box", "{s}");

    // Waiting for a slot there: under its machine, not among the services.
    let state = d.api_state();
    assert_eq!(state["services"], json!([]));
    let run = state["running"].as_array().unwrap().iter().find(|r| r["label"] == "away").unwrap().clone();
    assert_eq!((&run["machine"], &run["away"], &run["slot"]), (&json!("box"), &json!(true), &Value::Null));
    let seen = machine(&d, "box", |m| m["online"] == false);
    assert_eq!((&seen["running"], &seen["capacity"], &seen["away"]), (&json!(0), &json!(2), &json!(true)));
    assert_eq!(seen["note"], "off; the next run starts it");
    let doc = d.status_json();
    assert_eq!((&doc["active"], &doc["machines"][0]["state"]), (&json!(1), &json!("off")), "{doc}");
    assert_eq!((&doc["machines"][0]["running"], &doc["machines"][0]["waiting"]), (&json!(0), &json!(1)));
    let text = String::from_utf8(d.cmd(&["status"]).output().unwrap().stdout).unwrap();
    assert!(text.contains("slot=waiting machine=box"), "{text}");
    assert!(text.contains("machine name=box state=off running=0 waiting=1 capacity=2 note="), "{text}");

    // It says which slot it has, and the machine is up, with readings.
    let memory = json!({"total": 32e9, "used": 8e9, "pressure": "normal"});
    says(
        &d.root,
        json!({"online": true, "cpu_pct": 61, "ncpu": 16, "load": [9.5, 7.0, 3.0], "memory": memory, "extra": 1}),
    );
    fs::write(d.work.join("go"), "").unwrap();
    let seen = machine(&d, "box", |m| m["online"] == true && m["running"] == 1);
    assert_eq!(
        (&seen["stats"]["cpu_pct"], &seen["stats"]["ncpu"], &seen["note"]),
        (&json!(61), &json!(16), &Value::Null)
    );
    assert_eq!(d.status_of("away").unwrap()["slot"], 2);
    let text = String::from_utf8(d.cmd(&["status"]).output().unwrap().stdout).unwrap();
    assert!(text.contains("slot=2 machine=box"), "{text}");

    fs::write(d.work.join("end"), "").unwrap();
    assert_eq!(d.wait_exit("away", T), 0);
    let log = d.log_of("away");
    assert!(log.contains("away started on box at") && log.contains("slot=0"), "{log}");
    let done = d.api_state()["done"][0].clone();
    assert_eq!((&done["label"], &done["machine"]), (&json!("away"), &json!("box")));
    let history = fs::read_to_string(wait_for(T, || find(&d.data, "history")).unwrap()).unwrap();
    assert!(history.lines().any(|l| l.contains("away") && l.contains("box")), "{history}");
    assert_eq!(d.status_of("blocker").unwrap()["state"], "running", "the only slot was never needed");
}

fn find(dir: &Path, prefix: &str) -> Option<std::path::PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with(prefix))
}

/// A slot number of the machine's is not one of this machine's: local runs still get slots
/// 1 and 2, and an away run, which ends with the daemon, counts as one an update waits for.
#[test]
fn its_slot_is_not_one_of_this_machines() {
    let d = start(&[]);
    says(&d.root, json!({"online": true}));
    d.set_slots(2);
    d.submit("away", on(&d, "box", "echo '::slot 1'; sleep 60 & wait"));
    wait_for(T, || (d.status_of("away")?["slot"] == 1).then_some(())).expect("it holds slot 1 there");
    assert_eq!(d.api_state()["idle"], false);
    for name in ["one", "two"] {
        d.submit(name, d.job("sleep 60 & wait"));
    }
    let mut slots: Vec<i64> = ["one", "two"].map(|n| d.wait_state(n, "running", T)["slot"].as_i64().unwrap()).to_vec();
    slots.sort_unstable();
    assert_eq!(slots, [1, 2]);
    let state = d.api_state();
    assert_eq!(state["slots"].as_array().unwrap().len(), 2);
    assert_eq!(state["machines"][0]["running"], 2, "{}", state["machines"]);
}

#[test]
fn a_machine_that_gives_no_readings_or_is_not_configured_is_still_shown() {
    let d = start(&[]);
    let seen = machine(&d, "box", |m| m["note"].is_string());
    assert!(seen["online"].is_null() && seen["note"].as_str().unwrap().starts_with("no readings: "), "{seen}");
    d.submit("other", on(&d, "farm", "sleep 60 & wait"));
    d.wait_state("other", "running", T);
    let farm = machine(&d, "farm", |_| true);
    // A run that names a worker is listed under it, not beside it.
    d.submit("near", on(&d, "air", "sleep 60 & wait"));
    d.wait_state("near", "running", T);
    let state = d.api_state();
    let named: Vec<&str> = state["machines"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
    assert_eq!(named, ["local", "air", "box", "farm"]);
    assert_eq!(d.status_json()["machines"].as_array().unwrap().len(), 2);
    assert_eq!((&farm["capacity"], &farm["online"], &farm["away"]), (&json!(0), &Value::Null, &json!(true)));
}

/// One held back here, by its group say, still says where it will run.
#[test]
fn a_waiting_run_says_which_machine_it_is_for() {
    let d = start(&[]);
    let grouped = |command: &str| {
        let mut job = on(&d, "box", command);
        job["group"] = json!("one");
        job
    };
    d.submit("first", grouped("sleep 60 & wait"));
    d.wait_state("first", "running", T);
    d.submit("second", grouped("true"));
    d.wait_state("second", "queued", T);
    let waiter = d.status_json()["waiters"][0].clone();
    assert_eq!((&waiter["on"], &waiter["group"]), (&json!("box"), &json!("one")), "{waiter}");
    let text = String::from_utf8(d.cmd(&["status"]).output().unwrap().stdout).unwrap();
    assert!(text.contains("group=one on=box lane=none"), "{text}");
}

/// Asking may cost a call to a cloud provider, so an idle machine is asked far less often.
#[test]
fn a_machine_is_asked_often_only_while_a_run_is_on_it() {
    let d = start(&[("DRMANHATTAN_WORKER_POLL_SECONDS", "1")]);
    says(&d.root, json!({"online": true}));
    let asked = || fs::read_to_string(d.root.join("asked")).unwrap_or_default().lines().count();
    wait_for(T, || (asked() == 1).then_some(())).expect("asked at the start");
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(asked(), 1, "idle: once in twenty seconds");
    d.submit("away", on(&d, "box", "sleep 60 & wait"));
    d.wait_state("away", "running", T);
    wait_for(Duration::from_secs(15), || (asked() >= 4).then_some(())).expect("asked at every poll");
}
