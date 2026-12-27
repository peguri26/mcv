use anyhow::Result;

use crate::core::config::Config;

// A proxy URL can contain a password or a token. Show only the endpoint.
fn proxy_endpoint(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    match reqwest::Url::parse(value) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url.origin().ascii_serialization(),
        _ => "<set>".to_string(),
    }
}

pub async fn get(key: &str, json: bool) -> Result<()> {
    let cfg = Config::load()?;
    let value = match key {
        "proxy-url" => proxy_endpoint(&cfg.proxy_url),
        "proxy" => cfg
            .proxy
            .iter()
            .map(|p| proxy_endpoint(p))
            .collect::<Vec<_>>()
            .join(","),
        _ => cfg.get_str(key)?,
    };
    if json {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        println!("{value}");
    }
    Ok(())
}

pub async fn set(key: &str, value: &str) -> Result<()> {
    let mut cfg = Config::load()?;
    let old = cfg.set_str(key, value)?;
    if matches!(key, "proxy" | "proxy-url") {
        crate::util::info(format!("{key} updated"));
        return Ok(());
    }
    if key == "curseforge-key" {
        crate::util::info(if value.is_empty() {
            "curseforge-key cleared"
        } else {
            "curseforge-key set"
        });
        return Ok(());
    }
    match old.is_empty() {
        true => crate::util::info(format!("{key} = {value}")),
        false => crate::util::info(format!("{key} = {value} (previous: {old})")),
    }
    Ok(())
}

/// Show only that a secret is set, never the secret itself
fn mask(secret: &str) -> String {
    if secret.is_empty() {
        String::new()
    } else {
        "<set>".to_owned()
    }
}

pub async fn list(json: bool) -> Result<()> {
    let cfg = Config::load()?;
    // A public application ID is not secret, but a malformed manually edited
    // config might contain something else. Validate before printing.
    let microsoft_client_id = cfg.get_str("microsoft-client-id")?;
    let proxy = cfg
        .proxy
        .iter()
        .map(|p| proxy_endpoint(p))
        .collect::<Vec<_>>();
    let proxy_url = proxy_endpoint(&cfg.proxy_url);
    if json {
        let v = serde_json::json!({
            "curseforge_key": mask(&cfg.curseforge_key),
            "microsoft_client_id": microsoft_client_id,
            "curseforge_source": cfg.curseforge_source,
            "mirror": cfg.mirror,
            "proxy": proxy,
            "proxy_url": proxy_url,
            "log_level": cfg.log_level,
            "concurrency": cfg.concurrency,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        println!("curseforge-key = {}", mask(&cfg.curseforge_key));
        println!("microsoft-client-id = {microsoft_client_id}");
        println!("curseforge-source = {}", cfg.curseforge_source);
        println!("mirror = {}", cfg.mirror);
        println!("proxy = {}", proxy.join(","));
        println!("proxy-url = {proxy_url}");
        println!("log-level = {}", cfg.log_level);
        println!("concurrency = {}", cfg.concurrency);
    }
    Ok(())
}
