use manatan_sdk::{
    browser::{self, WebViewRequest, WebViewResponse, WebViewScript, WebViewWait},
    Error, Result,
};
use serde::de::DeserializeOwned;

use crate::{DatasetManga, BASE_URL};

const RESPONSE_ID: &str = "soraraw-response";
const BROWSER_SCRIPT: &str = include_str!("site_fetch.js");

pub fn text(url: &str, max_bytes: u64) -> Result<String> {
    let target = serde_json::to_string(url)?;
    fetch(&format!("readText({target}, {max_bytes})"))
}

pub fn search(query: &str) -> Result<Vec<DatasetManga>> {
    let words = query.to_lowercase();
    let words = serde_json::to_string(&words.split_whitespace().collect::<Vec<_>>())?;
    fetch(&format!("searchCatalog({words})"))
}

fn fetch<T: DeserializeOwned>(operation: &str) -> Result<T> {
    let script = BROWSER_SCRIPT.replace("MANATAN_SITE_OPERATION", operation);
    let mut request = serde_json::to_value(WebViewRequest {
        // Use the existing same-origin catalog metadata as a lightweight document.
        url: format!("{BASE_URL}/config.json"),
        cookie_url: Some(BASE_URL.into()),
        timeout_ms: Some(35_000),
        wait_for: Some(WebViewWait::Script {
            script: format!(
                r#"location.origin === {} && document.readyState !== "loading" && !/just a moment|checking your browser/i.test(document.title)"#,
                serde_json::to_string(BASE_URL)?
            ),
        }),
        scripts: vec![WebViewScript {
            id: Some(RESPONSE_ID.into()),
            // The host awaits the returned promise and delivers its result once.
            script,
            ..Default::default()
        }],
        ..Default::default()
    })?;
    // Older hosts ignore reuseDocument and navigate normally.
    request["session"] = serde_json::json!({
        "id": "catalog-fetch",
        "persistence": "ephemeral",
        "reuseDocument": true
    });
    let response: WebViewResponse = browser::open(&request)?;
    let value = response
        .script_results
        .into_iter()
        .find(|result| result.id.as_deref() == Some(RESPONSE_ID))
        .and_then(|result| result.value)
        .ok_or_else(|| Error::new("SoraRaw browser response was unavailable"))?;
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(Error::new(error));
    }
    let data = value
        .get("data")
        .ok_or_else(|| Error::new("SoraRaw browser response was empty"))?;
    serde_json::from_value(data.clone()).map_err(Into::into)
}
