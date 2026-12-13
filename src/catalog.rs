// Copyright 2026 Spunky Tensor
// SPDX-License-Identifier: Apache-2.0

//! Opt-in public OpenRouter metadata. Only refresh uses the network; loading a
//! snapshot never sends credentials or checks for a newer version.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::RwLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Snapshot {
    version: u32,
    fetched_unix: u64,
    video: Vec<Video>,
    text: Vec<Model>,
    speech: Vec<Model>,
}

// Keep OpenRouter's decimal strings and SKU names so benchmark tooling can
// inspect token prices without confusing them with per-second video prices.
#[derive(Deserialize, Serialize)]
struct Model {
    id: String,
    // Some models publish arrays of pricing tiers alongside the base rates.
    pricing: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize, Serialize)]
struct Video {
    id: String,
    supported_durations: Option<Vec<i32>>,
    supported_resolutions: Option<Vec<String>>,
    supported_aspect_ratios: Option<Vec<String>>,
    supported_frame_images: Option<Vec<String>>,
    generate_audio: Option<bool>,
    pricing_skus: BTreeMap<String, String>,
}

impl Video {
    fn rate(&self, resolution: &str) -> Option<f64> {
        if self
            .supported_resolutions
            .as_ref()
            .is_some_and(|rs| !rs.iter().any(|r| r == resolution))
        {
            return None;
        }
        // Google's unsuffixed rate covers 1080p (and 720p if not priced
        // separately). Omni lists only bundled audio, even for muted output.
        for (sku, divisor) in [
            ("duration_seconds_without_audio", 1.0),
            ("duration_seconds", 1.0),
            ("cents_per_video_output_second", 100.0),
            ("cents_per_second_output", 100.0),
            ("duration_seconds_with_audio", 1.0),
        ] {
            if let Some(value) = self
                .pricing_skus
                .get(&format!("{sku}_{resolution}"))
                .or_else(|| self.pricing_skus.get(sku))
            {
                return value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|v| v / divisor);
            }
        }
        // OpenRouter's Seedance 2.5 Flash video-only 720p quote uses
        // 1280 * 720 * 24 / 1024 tokens/s for both portrait and landscape.
        if self.id == "bytedance/seedance-2.5-flash" && resolution == "720p" {
            let price = self
                .pricing_skus
                .get("video_tokens_without_audio")?
                .parse::<f64>()
                .ok()?
                * 21_600.0;
            return (price.is_finite() && price > 0.0).then_some(price);
        }
        None
    }
}

static ACTIVE: RwLock<Vec<Video>> = RwLock::new(Vec::new());

pub fn durations(model: &str) -> Option<Vec<u32>> {
    let active = ACTIVE.read().ok()?;
    let raw = active
        .iter()
        .find(|v| v.id == model)?
        .supported_durations
        .as_ref()?;
    // Some providers use -1 for automatic duration, and Veo Lite returns 8,4,6.
    let mut seconds: Vec<_> = raw.iter().filter(|&&s| s > 0).map(|&s| s as u32).collect();
    seconds.sort_unstable();
    seconds.dedup();
    (!seconds.is_empty()).then_some(seconds)
}

pub fn rate(model: &str, resolution: &str) -> Option<f64> {
    ACTIVE
        .read()
        .ok()?
        .iter()
        .find(|v| v.id == model)?
        .rate(resolution)
}

impl Snapshot {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1,
            "unsupported catalog version {}",
            self.version
        );
        ensure!(
            !self.video.is_empty() && !self.text.is_empty() && !self.speech.is_empty(),
            "incomplete OpenRouter catalog"
        );
        ensure!(
            self.video
                .iter()
                .any(|v| v.rate("720p").is_some() || v.rate("1080p").is_some()),
            "catalog contains no usable per-second rates"
        );
        Ok(())
    }
}

pub fn load(path: &Path) -> Result<()> {
    let bytes = fs::read(path).with_context(|| format!("reading catalog {}", path.display()))?;
    let snapshot: Snapshot =
        serde_json::from_slice(&bytes).context("invalid OpenRouter catalog")?;
    snapshot.validate()?;
    *ACTIVE.write().expect("catalog lock poisoned") = snapshot.video;
    Ok(())
}

async fn fetch<T: DeserializeOwned>(client: &reqwest::Client, endpoint: &str) -> Result<Vec<T>> {
    #[derive(Deserialize)]
    struct Response<T> {
        data: Vec<T>,
    }
    let url = format!("https://openrouter.ai/api/v1/{endpoint}");
    let response = client.get(url).send().await?.error_for_status()?;
    Ok(response
        .json::<Response<T>>()
        .await
        .with_context(|| format!("parsing OpenRouter {endpoint}"))?
        .data)
}

pub async fn refresh(path: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let (video, text, speech) = tokio::try_join!(
        fetch(&client, "videos/models"),
        fetch(&client, "models"),
        fetch(&client, "models?output_modalities=speech"),
    )?;
    let snapshot = Snapshot {
        version: 1,
        fetched_unix: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        video,
        text,
        speech,
    };
    snapshot.validate()?;
    fs::write(path, serde_json::to_vec_pretty(&snapshot)?)
        .with_context(|| format!("writing catalog {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seedance_flash_prices_only_supported_output() {
        let model: Video = serde_json::from_str(
            r#"{
            "id":"bytedance/seedance-2.5-flash",
            "supported_resolutions":["480p","720p"],
            "pricing_skus":{"video_tokens_without_audio":"0.000007"}
        }"#,
        )
        .unwrap();
        assert!((model.rate("720p").unwrap() - 0.1512).abs() < f64::EPSILON);
        assert_eq!(model.rate("1080p"), None);
    }

    #[test]
    fn offline_snapshot_drives_silent_rates_and_clip_lengths() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("reelmaestro-catalog-{}.json", std::process::id()));
        fs::write(
            &path,
            r#"{
            "version":1,"fetched_unix":123,
            "text":[{"id":"writer","pricing":{"prompt":"0.000002"}}],
            "speech":[{"id":"narrator","pricing":{"completion":"0.000009"}}],
            "video":[{"id":"test/silent","supported_durations":[8,-1,4,6,4],"pricing_skus":{
                "duration_seconds_with_audio_720p":"0.30",
                "duration_seconds_without_audio_720p":"0.02",
                "duration_seconds_without_audio":"0.07"}},
                {"id":"test/cents","pricing_skus":{"cents_per_second_output":"7"}},
                {"id":"test/tokens","pricing_skus":{"video_tokens":"0.000007"}}]
        }"#,
        )?;
        let result = load(&path);
        fs::remove_file(path)?;
        result?;
        assert_eq!(durations("test/silent"), Some(vec![4, 6, 8]));
        assert_eq!(durations("test/cents"), None);
        assert_eq!(
            crate::config::video_cost_per_second("test/silent", "720p"),
            0.02
        );
        assert_eq!(
            crate::config::video_cost_per_second("test/silent", "1080p"),
            0.07
        );
        assert!(!crate::config::video_cost_is_guess("test/silent"));
        assert_eq!(rate("test/cents", "720p"), Some(0.07));
        assert!(crate::config::video_cost_is_guess("test/tokens"));
        Ok(())
    }
}
