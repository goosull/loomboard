use serde::{Deserialize, Serialize, Serializer};
use std::{
    collections::HashSet,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const STALE_SECONDS: i64 = 6 * 3600;

#[derive(Deserialize)]
struct Row {
    id: i64,
    content: String,
    created_at: i64,
}

#[derive(Serialize)]
struct BotReport {
    entries_24h: usize,
    sessions_24h: usize,
    last_age_s: Option<i64>,
}

struct Report(Vec<(String, BotReport)>);

#[derive(Serialize)]
struct Output {
    report: Report,
    gaps: Vec<String>,
}

impl Serialize for Report {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(k, v)| (k, v)))
    }
}

fn is_gap(report: &BotReport) -> bool {
    report.entries_24h == 0 || report.last_age_s.unwrap_or(0) > STALE_SECONDS
}

pub fn run(args: &[String]) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|runtime| runtime.block_on(coverage(args)));
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn coverage(args: &[String]) -> Result<i32, Box<dyn std::error::Error>> {
    let usage = "usage: loomboard coverage --bots a,b,c [--board <url>]";
    let (mut bots, mut base) = (None, "http://127.0.0.1:18787".to_string());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--bots", Some(v)) => bots = Some(v.split(',').map(String::from).collect::<Vec<_>>()),
            ("--board", Some(v)) => base = v.trim_end_matches('/').to_string(),
            _ => return Err(usage.into()),
        }
    }
    let bots = bots.ok_or(usage)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let mut report = Vec::new();
    for bot in bots {
        let topic = format!("capture-{bot}");
        let (mut rows, mut before) = (Vec::<Row>::new(), None);
        loop {
            let mut url = reqwest::Url::parse(&format!("{base}/entries"))?;
            url.query_pairs_mut()
                .append_pair("topic", &topic)
                .append_pair("limit", "200");
            if let Some((time, id)) = before {
                url.query_pairs_mut()
                    .append_pair("before_time", &format!("{time}"))
                    .append_pair("before_id", &format!("{id}"));
            }
            let body = client
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            let batch: Vec<Row> = serde_json::from_str(&body)?;
            let done =
                batch.len() < 200 || batch.last().is_some_and(|r| r.created_at < now - 86400);
            before = batch.last().map(|r| (r.created_at, r.id));
            rows.extend(batch.into_iter().filter(|r| r.created_at >= now - 86400));
            if done {
                break;
            }
        }
        let last = rows.iter().map(|r| r.created_at).max();
        let sessions: HashSet<&str> = rows
            .iter()
            .filter_map(|r| r.content.rsplit_once("src: ").map(|(_, s)| s))
            .collect();
        report.push((
            bot,
            BotReport {
                entries_24h: rows.len(),
                sessions_24h: sessions.len(),
                last_age_s: last.map(|t| now - t),
            },
        ));
    }
    let gaps: Vec<String> = report
        .iter()
        .filter(|(_, r)| is_gap(r))
        .map(|(b, _)| b.clone())
        .collect();
    let code = if gaps.is_empty() { 0 } else { 1 };
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    Output {
        report: Report(report),
        gaps,
    }
    .serialize(&mut serde_json::Serializer::with_formatter(
        &mut out, formatter,
    ))?;
    println!("{}", String::from_utf8(out)?);
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_after_six_hours_or_empty() {
        let report = |entries_24h, last_age_s| BotReport {
            entries_24h,
            sessions_24h: 1,
            last_age_s,
        };
        assert!(!is_gap(&report(3, Some(STALE_SECONDS))));
        assert!(is_gap(&report(3, Some(STALE_SECONDS + 1))));
        assert!(is_gap(&report(0, None)));
    }
}
