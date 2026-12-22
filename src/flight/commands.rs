//! Command-line entry points. None of them opens a desktop session, takes the
//! input claim or needs a credential.
use super::*;
use crate::models::motor::uia::{Scan, fixture};

type Error = Box<dyn std::error::Error + Send + Sync>;

fn read(session: &Path) -> Result<report::Events, Error> {
    let path = session.join(EVENTS);
    let text = fs::read(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    Ok(report::Events::parse(&String::from_utf8_lossy(&text)))
}

fn root() -> Result<PathBuf, Error> {
    Ok(default_root().ok_or("Home directory unavailable")?)
}

pub fn report(session: Option<&str>, last: Option<usize>) -> Result<Value, Error> {
    report_in(&root()?, session, last)
}

fn report_in(root: &Path, session: Option<&str>, last: Option<usize>) -> Result<Value, Error> {
    let session = store::find(root, session)?;
    let mut value = report::build(&read(&session)?, last);
    value["path"] = json!(session);
    Ok(value)
}

pub fn report_text(report: &Value) -> String {
    report::render(report)
}

pub fn fixture(
    event: &str,
    session: Option<&str>,
    expect: &str,
    out: Option<&Path>,
) -> Result<Value, Error> {
    fixture_in(&root()?, event, session, expect, out)
}

fn fixture_in(
    root: &Path,
    event: &str,
    session: Option<&str>,
    expect: &str,
    out: Option<&Path>,
) -> Result<Value, Error> {
    let session = store::find(root, session)?;
    let id = event.trim_start_matches(['e', '#']).parse::<u64>();
    let id = id.map_err(|_| "Expected an event number from `deskdive flight report`")?;
    let (query, scan) = read(&session)?.scan(id)?;
    let scan: Scan =
        serde_json::from_value(scan).map_err(|e| format!("Unreadable scan snapshot: {e}"))?;
    let exported = fixture::export(&query, &scan, expect)?;
    let json = exported.fixture.to_json();
    if let Some(path) = out {
        // Never replace a case that is already part of the suite.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .and_then(|mut file| file.write_all(json.as_bytes()))
            .map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    }
    Ok(json!({
        "path": out,
        "fixture": out.is_none().then_some(json),
        "ranking_reproduced": true,
        "passes": exported.passes,
        "query": query,
        "kept_words": exported.kept,
        "windows": exported.fixture.windows.len(),
        "elements": exported.fixture.elements.len(),
    }))
}

#[cfg(windows)]
pub async fn uia_probe(
    query: &str,
    foreground: Option<String>,
    repeat: usize,
    hit_test: bool,
) -> Result<Value, Error> {
    use crate::{desktop::win32, models::ModelError};

    win32::interactive_desktop().map_err(|reason| {
        ModelError::Unavailable(format!(
            "No interactive Windows desktop: {reason}. Run uia-probe from the signed-in user's session"
        ))
    })?;
    let monitors =
        win32::enumerate_monitors().map_err(|e| ModelError::Unavailable(e.to_string()))?;
    let screen = crate::desktop::CoordinateMapper::new(monitors.clone())?.bounds(None)?;
    let mut report =
        crate::models::motor::uia::probe(query, screen, foreground.clone(), repeat, hit_test)
            .await?;
    if report["windows"].as_array().is_none_or(Vec::is_empty) {
        return Err(ModelError::Unavailable(
            "No visible windows. This process cannot see the signed-in user's desktop".into(),
        )
        .into());
    }
    report["simulated_foreground"] = json!(foreground);
    report["desktop"] = json!(screen);
    report["monitors"] = json!(monitors);
    Ok(report)
}

#[cfg(not(windows))]
pub async fn uia_probe(_: &str, _: Option<String>, _: usize, _: bool) -> Result<Value, Error> {
    Err(crate::models::ModelError::Unavailable("uia-probe requires Windows".into()).into())
}

pub fn probe_text(report: &Value) -> String {
    report::render_probe(report)
}
