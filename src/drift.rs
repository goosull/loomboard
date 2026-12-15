use serde::Serialize;
use serde_json::{json, Value};
use std::process::Command;

const PAGE: usize = 200;

#[derive(Serialize)]
struct Drift {
    decision_id: Value,
    automation: String,
    expected: Value,
    actual: String,
    machine: String,
}

#[derive(Serialize)]
struct Conflict {
    automation: Value,
    machine: String,
    decision_ids: Vec<Value>,
}

#[derive(Serialize)]
struct Report {
    checked: usize,
    ok: usize,
    drift: Vec<Drift>,
    invalid: Vec<Value>,
    conflicts: Vec<Conflict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report_only: Option<String>,
    repeat_corrections_14d: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    applied: Option<Vec<Vec<String>>>,
}

type Machines = Vec<(String, Vec<Value>)>;
type Error = Box<dyn std::error::Error>;

async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value, Error> {
    Ok(serde_json::from_slice(
        &client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?,
    )?)
}

async fn read_pages(client: &reqwest::Client, base: &str) -> Result<Vec<Value>, Error> {
    let (mut rows, mut offset) = (Vec::new(), 0);
    loop {
        let url = format!("{base}/decisions?limit={PAGE}&offset={offset}");
        let page: Vec<Value> = serde_json::from_value(get_json(client, &url).await?)?;
        let n = page.len();
        rows.extend(page);
        if n < PAGE {
            return Ok(rows);
        }
        offset += PAGE;
    }
}

fn ids_statuses(rows: &[Value]) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .map(|d| format!("{}\u{0}{}", d["id"], d["status"]))
        .collect();
    v.sort();
    v
}

async fn fetch_decisions(client: &reqwest::Client, base: &str) -> (Vec<Value>, Option<String>) {
    let base = base.trim_end_matches('/');
    let mut rows = Vec::new();
    let result: Result<Option<String>, Error> = async {
        let probe: Vec<Value> =
            serde_json::from_value(get_json(client, &format!("{base}/decisions?limit=1")).await?)?;
        let mut problem =
            (probe.len() > 1).then(|| "server ignores limit, so paging is unconfirmed".to_string());
        rows = read_pages(client, base).await?;
        if problem.is_none()
            && ids_statuses(&rows) != ids_statuses(&read_pages(client, base).await?)
        {
            problem = Some("decisions changed between two reads".into());
        }
        Ok(problem)
    }
    .await;
    let problem = result.unwrap_or_else(|e| Some(e.to_string()));
    rows.retain(|d| !d["expected_state"].is_null());
    (rows, problem)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn invalid_reason(exp: &Value) -> Option<&'static str> {
    let Some(obj) = exp.as_object() else {
        return Some("expected_state is not an object");
    };
    if obj
        .get("automation")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Some("automation must be a non-empty string");
    }
    let state = obj.get("state").unwrap_or(&Value::Null);
    if !(state.is_null()
        || ["removed", "disabled", "enabled"]
            .iter()
            .any(|s| state == s))
    {
        return Some("unknown state");
    }
    let cadence = obj.get("cadence");
    if cadence.is_some_and(|c| !c.is_string()) {
        return Some("cadence must be a string");
    }
    (!truthy(state) && !cadence.is_some_and(truthy)).then_some("needs state or cadence")
}

fn targets<'a>(name: &str, machines: &'a Machines) -> Vec<(&'a str, &'a Value)> {
    machines
        .iter()
        .flat_map(|(m, autos)| autos.iter().map(move |a| (m.as_str(), a)))
        .filter(|(_, a)| a["name"] == name || a["id"] == name)
        .collect()
}

fn compare(decision: &Value, machines: &Machines) -> Vec<Drift> {
    let exp = &decision["expected_state"];
    let name = exp["automation"].as_str().unwrap_or_default();
    let (state, cadence) = (
        exp["state"].as_str(),
        exp["cadence"].as_str().filter(|c| !c.is_empty()),
    );
    let found = targets(name, machines);
    let mut drift = Vec::new();
    let mut add = |machine: &str, actual: String| {
        drift.push(Drift {
            decision_id: decision["id"].clone(),
            automation: name.into(),
            expected: exp.clone(),
            actual,
            machine: machine.into(),
        });
    };
    match state {
        Some("removed") => found.iter().for_each(|(m, _)| add(m, "present".into())),
        Some("disabled") => {
            for (m, _) in found.iter().filter(|(_, a)| truthy(&a["enabled"])) {
                add(m, "enabled".into());
            }
        }
        Some("enabled") => {
            if found.is_empty() {
                add("all", "absent".into());
            }
            for (m, _) in found.iter().filter(|(_, a)| !truthy(&a["enabled"])) {
                add(m, "disabled".into());
            }
        }
        _ => {}
    }
    if let (true, Some(cadence)) = (state != Some("removed"), cadence) {
        for (m, a) in &found {
            let rrule = a["rrule"].as_str().unwrap_or_default();
            if rrule.to_lowercase() != cadence.to_lowercase() {
                let shown = match &a["rrule"] {
                    Value::Null => "None".into(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                add(m, format!("cadence {shown}"));
            }
        }
    }
    drift
}

fn report(
    decisions: &[Value],
    machines: &Machines,
    page_error: Option<&str>,
    apply: bool,
) -> Report {
    let (mut drift, mut bad, mut invalid, mut valid) = (Vec::new(), 0, Vec::new(), Vec::new());
    for d in decisions {
        if let Some(why) = invalid_reason(&d["expected_state"]) {
            invalid.push(json!({"decision_id": d["id"], "reason": why}));
            continue;
        }
        valid.push(d);
        let found = compare(d, machines);
        bad += usize::from(!found.is_empty());
        drift.extend(found);
    }
    let mut wanted: Vec<((&str, &Value), Vec<&Value>)> = Vec::new();
    for d in valid.iter().filter(|d| d["status"] == "active") {
        let name = d["expected_state"]["automation"]
            .as_str()
            .unwrap_or_default();
        for (m, a) in targets(name, machines) {
            match wanted.iter_mut().find(|(k, _)| *k == (m, &a["id"])) {
                Some((_, ds)) => ds.push(d),
                None => wanted.push(((m, &a["id"]), vec![d])),
            }
        }
    }
    let mut conflicts = Vec::new();
    for ((m, aid), ds) in wanted {
        let distinct = |key: &str| {
            let mut v: Vec<String> = ds
                .iter()
                .filter_map(|d| d["expected_state"][key].as_str().filter(|s| !s.is_empty()))
                .map(|s| {
                    if key == "cadence" {
                        s.to_lowercase()
                    } else {
                        s.into()
                    }
                })
                .collect();
            v.sort();
            v.dedup();
            v.len()
        };
        if distinct("state") > 1 || distinct("cadence") > 1 {
            let mut ids: Vec<Value> = ds.iter().map(|d| d["id"].clone()).collect();
            ids.sort_by_key(|v| v.as_i64());
            conflicts.push(Conflict {
                automation: aid.clone(),
                machine: m.into(),
                decision_ids: ids,
            });
        }
    }
    let report_only = page_error
        .map(|e| {
            format!("could not confirm a complete, consistent read ({e}); --apply is disabled")
        })
        .or_else(|| {
            apply.then(|| {
                "--apply is disabled because no trusted owner authorization source is available"
                    .into()
            })
        });
    Report {
        checked: valid.len(),
        ok: valid.len() - bad,
        drift,
        invalid,
        conflicts,
        report_only,
        repeat_corrections_14d: Value::Null,
        applied: apply.then(Vec::new),
    }
}

fn list_automations(env: &str) -> Result<Vec<Value>, Error> {
    let args = ["automations", "list", "--json", "--environment", env];
    let out = Command::new("orca").args(args).output()?;
    if !out.status.success() {
        return Err(format!("orca {} failed: {}", args.join(" "), out.status).into());
    }
    let parsed: Value = serde_json::from_slice(&out.stdout)?;
    Ok(serde_json::from_value(
        parsed["result"]["automations"].clone(),
    )?)
}

fn scan(
    envs: Vec<String>,
    mut list: impl FnMut(&str) -> Result<Vec<Value>, Error>,
) -> Result<Machines, Error> {
    let mut machines: Machines = Vec::new();
    for env in std::iter::once("local".to_string()).chain(envs) {
        if !machines.iter().any(|(m, _)| *m == env) {
            let autos = list(&env)?;
            machines.push((env, autos));
        }
    }
    Ok(machines)
}

pub async fn run(args: &[String]) -> Result<(), Error> {
    let (mut apply, mut board, mut envs) = (false, std::env::var("LOOMBOARD_URL").ok(), Vec::new());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--apply" => apply = true,
            "--board" => board = it.next().cloned(),
            "--environment" => envs.push(it.next().ok_or("--environment needs a value")?.clone()),
            _ => return Err(
                "usage: loomboard drift-check [--apply] [--board <url>] [--environment <name>]..."
                    .into(),
            ),
        }
    }
    let board = board.ok_or("set --board or LOOMBOARD_URL")?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let (decisions, page_error) = fetch_decisions(&client, &board).await;
    let machines = scan(envs, list_automations)?;
    let mut rep = report(&decisions, &machines, page_error.as_deref(), apply);
    let url = format!(
        "{}/decisions/corrections?days=14",
        board.trim_end_matches('/')
    );
    rep.repeat_corrections_14d = match get_json(&client, &url).await {
        Ok(Value::Object(o)) => o.get("count").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    println!("{}", serde_json::to_string_pretty(&rep)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_matches_still_report_drift_when_apply_is_requested() {
        let decisions: Vec<Value> = serde_json::from_value(json!([
            {"id": 1, "status": "active", "expected_state": {"automation": "nightly", "state": "removed"}},
            {"id": 2, "status": "active", "expected_state": {"automation": "sync", "state": "enabled", "cadence": "FREQ=DAILY"}},
            {"id": 3, "status": "waiting-on:bot", "expected_state": {"automation": "old", "state": "disabled"}},
            {"id": 4, "status": "active", "expected_state": {"automation": "ok-one", "state": "enabled"}}
        ]))
        .unwrap();
        let machines: Machines = vec![
            (
                "local".into(),
                serde_json::from_value(json!([
                    {"id": "a1", "name": "nightly", "enabled": true, "rrule": "FREQ=DAILY"},
                    {"id": "a2", "name": "sync", "enabled": true, "rrule": "freq=weekly"},
                    {"id": "a4", "name": "ok-one", "enabled": true, "rrule": null}
                ]))
                .unwrap(),
            ),
            (
                "box".into(),
                vec![json!({"id": "b3", "name": "old", "enabled": true, "rrule": null})],
            ),
        ];
        let rep = report(&decisions, &machines, None, false);
        assert_eq!((rep.checked, rep.ok), (4, 1));
        let got: Vec<_> = rep
            .drift
            .iter()
            .map(|e| (e.decision_id.clone(), e.actual.as_str(), e.machine.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (json!(1), "present", "local"),
                (json!(2), "cadence freq=weekly", "local"),
                (json!(3), "enabled", "box")
            ]
        );
        let out = serde_json::to_value(&rep).unwrap();
        assert_eq!(
            out["drift"][0],
            json!({"decision_id": 1, "automation": "nightly", "expected": {"automation": "nightly", "state": "removed"}, "actual": "present", "machine": "local"})
        );
        assert!(out.get("applied").is_none());
        assert!(out.get("report_only").is_none());

        let applied = serde_json::to_value(report(&decisions, &machines, None, true)).unwrap();
        assert_eq!(applied["drift"], out["drift"]);
        assert_eq!(applied["applied"], json!([]));
        assert!(applied["report_only"].is_string());
    }

    #[test]
    fn exact_target_and_requested_action_do_not_authorize_apply() {
        let machines = vec![(
            "box".into(),
            vec![json!({"id": "a1", "name": "nightly", "enabled": true, "rrule": "FREQ=WEEKLY"})],
        )];
        for status in ["active", "waiting-on:owner", "superseded", "inactive"] {
            for (state, cadence, actual) in [
                ("removed", None, "present"),
                ("disabled", None, "enabled"),
                ("enabled", Some("FREQ=DAILY"), "cadence FREQ=WEEKLY"),
            ] {
                let mut expected =
                    json!({"automation": "a1", "state": state, "environment": "box"});
                if let Some(cadence) = cadence {
                    expected["cadence"] = json!(cadence);
                }
                let decision = json!({
                    "id": 1, "actor": "owner", "status": status,
                    "text": "I approve this automation change", "expected_state": expected,
                });
                let out = serde_json::to_value(report(&[decision], &machines, None, true)).unwrap();
                assert_eq!(out["drift"].as_array().unwrap().len(), 1);
                assert_eq!(out["drift"][0]["automation"], "a1");
                assert_eq!(out["drift"][0]["machine"], "box");
                assert_eq!(out["drift"][0]["actual"], actual);
                assert_eq!(out["applied"], json!([]));
                assert_eq!(out["report_only"], "--apply is disabled because no trusted owner authorization source is available");
            }
        }
    }

    #[test]
    fn incomplete_read_keeps_its_diagnostic() {
        let out =
            serde_json::to_value(report(&[], &vec![], Some("incomplete page"), true)).unwrap();
        assert_eq!(out["applied"], json!([]));
        assert_eq!(
            out["report_only"],
            "could not confirm a complete, consistent read (incomplete page); --apply is disabled"
        );
    }

    #[test]
    fn repeated_environment_is_scanned_once() {
        let envs = ["local", "box", "local", "box"].map(String::from).to_vec();
        let mut calls = Vec::new();
        let machines = scan(envs, |env| {
            calls.push(env.to_string());
            let name = if env == "local" { "nightly" } else { "other" };
            Ok(vec![json!({"id": "a1", "name": name, "enabled": true})])
        })
        .unwrap();
        assert_eq!(calls, ["local", "box"]);
        let decision = json!({"id": 1, "status": "active", "expected_state": {"automation": "nightly", "state": "removed"}});
        let rep = report(&[decision], &machines, None, false);
        assert_eq!(rep.drift.len(), 1);
        assert_eq!(rep.drift[0].machine, "local");
    }
}
