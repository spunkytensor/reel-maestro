// Copyright 2026 Spunky Tensor
// SPDX-License-Identifier: Apache-2.0

//! Optional AI-generated video scenes via OpenRouter or the private local H3 provider.
//! Selected scenes become clips; failures fall back to `None` so the scene stays a still.

mod local;

pub use local::preflight_local;
use local::{generate_local_clip, LocalOutcome};

use std::path::{Path, PathBuf};

use futures::stream::{self, StreamExt};

use crate::config::{Config, VideoInputMode, VideoProvider};
use crate::images;
use crate::model::{Entity, Scene};
use crate::openrouter::{self, OpenRouter};

/// Cap on simultaneous in-flight Veo requests. Keeps us from hammering the provider (and
/// running up cost) while still overlapping the slow video generations.
const MAX_CONCURRENT: usize = 4;

#[derive(serde::Serialize)]
pub struct Shot {
    pub index: usize,
    pub seconds: u32,
    pub cost: f64,
    model: String,
    review: bool,
    match_cut: bool,
}

pub fn allocate(
    cfg: &Config,
    cli: &crate::Cli,
    durations: &[f64],
    ranked: &[usize],
    dir: Option<&Path>,
) -> Vec<Shot> {
    let mut remaining = cli.motion_budget.unwrap_or(f64::INFINITY);
    let mut shots = Vec::new();
    for (rank, &index) in ranked.iter().enumerate() {
        let reuse = dir.is_some_and(|d| d.join(format!("scene-{index:02}.mp4")).is_file());
        let hero = (cli.hero_shot && rank == 0 && cfg.video_provider == VideoProvider::Openrouter)
            .then_some("google/gemini-omni-1.2-flash");
        for model in hero.into_iter().chain([cfg.video_model.as_str()]) {
            let seconds = if reuse {
                0
            } else {
                snap_duration(model, durations[index])
            };
            let review = seconds > 0
                && cli.director.is_some()
                && cfg.validate_scene >= 2
                && cfg.video_provider == VideoProvider::Openrouter;
            let cost = seconds as f64
                * crate::config::video_cost_per_second(model, &cfg.video_resolution)
                + if review { 0.01 } else { 0.0 };
            if cost <= remaining + 1e-9 {
                shots.push(Shot {
                    index,
                    seconds,
                    cost,
                    model: model.to_owned(),
                    review,
                    match_cut: cli.match_cuts
                        && (model.starts_with("google/veo-3.1")
                            || model.starts_with("google/gemini-omni")
                            || model.starts_with("bytedance/seedance-2")),
                });
                remaining -= cost;
                break;
            }
        }
    }
    shots
}

pub fn motion_estimate(cfg: &Config, cli: &crate::Cli, durations: &[f64], ranked: &[usize]) -> f64 {
    allocate(cfg, cli, durations, ranked, None)
        .iter()
        .map(|s| s.cost)
        .sum()
}

async fn review_clip(
    or: &OpenRouter,
    path: &Path,
    reference: &str,
    prompt: &str,
) -> anyhow::Result<bool> {
    use serde_json::json;
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Review {
        usable: bool,
        reason: String,
    }
    let mut frames = vec![("Approved still".to_owned(), reference.to_owned())];
    let duration = crate::ffmpeg::duration_s(path)?;
    for fraction in [0.25, 0.55, 0.9] {
        let frame = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-ss",
                &(duration * fraction).to_string(),
                "-i",
            ])
            .arg(path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=384:-2",
                "-c:v",
                "mjpeg",
                "-f",
                "image2pipe",
                "-",
            ])
            .output()?;
        anyhow::ensure!(
            frame.status.success() && !frame.stdout.is_empty(),
            "could not sample clip"
        );
        frames.push((
            format!("Clip at {fraction}"),
            openrouter::data_url_from_image(&frame.stdout),
        ));
    }
    let verdict:Review=or.judge_json("Compare the ordered frames with the approved still and requested action. Reject only obvious identity changes, broken anatomy, impossible movement or unrelated cuts. Give a short reason.",prompt,&frames,"clip_review",json!({"type":"object","additionalProperties":false,"properties":{"usable":{"type":"boolean"},"reason":{"type":"string"}},"required":["usable","reason"]})).await?;
    std::fs::write(
        path.with_extension("review.json"),
        serde_json::to_vec_pretty(&verdict)?,
    )?;
    Ok(verdict.usable)
}

/// Veo 3.1 accepts at most three image ingredients per video request.
const MAX_REFERENCE_IMAGES: usize = 3;

/// Recurring Veo failure modes worth suppressing on every clip. Sent through OpenRouter's
/// provider passthrough (Veo has no top-level negative-prompt field); the submit falls back to
/// omitting it if the provider rejects the passthrough.
pub const NEGATIVE_PROMPT: &str = "text, captions, subtitles, watermark, logo, morphing, warping, \
     extra limbs, distorted face, flickering";

/// Generic motion used when the scriptwriter provided no `motion_prompt` (older `script.json`
/// resumes, or pre-upgrade scripts).
const DEFAULT_MOTION: &str =
    "Animate this image with subtle, natural motion and a slow, gentle camera move.";

/// Animate the selected scene indices into clips. Returns a per-scene vector aligned to
/// `scenes`: `Some(clip path)` where a clip was produced, `None` where the scene should stay
/// a Ken Burns still (either not selected, or generation failed).
// Mirrors `images::generate`: one call site, loosely-related pipeline inputs.
#[allow(clippy::too_many_arguments)]
pub async fn generate(
    or: &OpenRouter,
    scenes: &[Scene],
    characters: &[Entity],
    locations: &[Entity],
    images: &[PathBuf],
    durations: &[f64],
    shots: &[Shot],
    resolution: &str,
    dir: &Path,
    cfg: &Config,
) -> Vec<Option<PathBuf>> {
    if cfg.video_provider == VideoProvider::Local {
        let selected: std::collections::HashSet<usize> = shots.iter().map(|s| s.index).collect();
        let mut out: Vec<Option<PathBuf>> = (0..scenes.len())
            .map(|i| {
                let path = dir.join(format!("scene-{i:02}.mp4"));
                (selected.contains(&i) && path.exists()).then_some(path)
            })
            .collect();
        for i in shots.iter().map(|s| s.index) {
            let path = dir.join(format!("scene-{i:02}.mp4"));
            if path.exists() {
                println!("  scene {i}: reusing existing clip");
                out[i] = Some(path);
                continue;
            }
            let prompt = match cfg.video_input_mode {
                VideoInputMode::FirstFrame => build_video_prompt(&scenes[i], characters, locations),
                VideoInputMode::Text => format!(
                    "{}. {} One continuous shot, natural movement, no speech, no overlaid text.",
                    scenes[i].image_prompt, scenes[i].motion_prompt
                ),
            };
            let duration = snap_duration(&or.video_model, durations[i]);
            if durations[i] > 10.0 {
                eprintln!("  scene {i}: {:.1}s exceeds H3's longest requested clip; assembly will retime the 10s clip", durations[i]);
            }
            match generate_local_clip(cfg, i, &prompt, &images[i], duration, resolution, dir).await
            {
                Ok(LocalOutcome::Complete(path)) => out[i] = Some(path),
                Ok(LocalOutcome::Pending(message)) => {
                    eprintln!("  scene {i}: {message}; stopping local submissions so only one job remains outstanding");
                    break;
                }
                Err(error) => {
                    eprintln!("  scene {i}: local video failed ({error:#}); stopping submissions to avoid multiple possibly outstanding jobs");
                    break;
                }
            }
        }
        return out;
    }

    // Fan the jobs out concurrently (up to MAX_CONCURRENT) and collect (scene index, result)
    // pairs. `buffer_unordered` lets fast clips complete without waiting on slow ones, so we
    // carry the index through to re-sort into scene order afterward.
    let made: Vec<(usize, Option<PathBuf>)> = stream::iter(shots)
        .map(|shot| async move {
            let i=shot.index;
            // Reuse a clip already on disk instead of paying to regenerate it. This is what makes
            // selective regeneration work: delete just the scene-NN.mp4 you dislike, re-run with
            // --video, and only that one is regenerated (the rest are reused as-is). Mirrors how
            // scene stills are reused on --from resume.
            let path = dir.join(format!("scene-{i:02}.mp4"));
            if path.exists() {
                println!("  scene {i}: reusing existing clip");
                return (i, Some(path));
            }
            // Size the clip up to the scene's window, within the model's accepted lengths.
            let mut or=or.clone();
            or.video_model.clone_from(&shot.model);
            let duration = shot.seconds;
            let prompt = build_video_prompt(&scenes[i], characters, locations);
            // Use the already-generated still as the first frame (image-to-video) so the clip
            // animates the exact image the user previewed. A read failure just drops the frame.
            let frame = std::fs::read(&images[i])
                .ok()
                .map(|b| openrouter::data_url_from_image(&b));
            // The cast's saved reference portraits, as Veo "ingredients" for the text-to-video
            // fallback — if the judged first frame is rejected (e.g. Veo's person/face filter),
            // these keep the characters anchored instead of letting Veo reinvent them.
            let reference_urls = character_reference_urls(&scenes[i], dir);
            let last = scenes.get(i+1)
                .filter(|next| shot.match_cut && !next.location_id.is_empty() && next.location_id==scenes[i].location_id && next.cast_ids==scenes[i].cast_ids)
                .and_then(|_|std::fs::read(&images[i+1]).ok())
                .map(|bytes|openrouter::data_url_from_image(&bytes));
            let source=match (frame.as_deref(),last.as_deref()) {
                (Some(first),Some(last))=>openrouter::VideoSource::Match{first,last},
                (first,_)=>openrouter::VideoSource::Still{first,references:&reference_urls},
            };
            match or.generate_video(&prompt,source,duration,resolution).await
            {
                Ok(bytes) => match std::fs::write(&path, &bytes) {
                    Ok(()) => {
                        if let (true,Some(reference))=(shot.review,frame.as_deref()) {
                            match review_clip(&or,&path,reference,&prompt).await {
                                Ok(false)=>{
                                    eprintln!("  scene {i}: review rejected clip; using approved still");
                                    if let Err(err)=std::fs::rename(&path,path.with_extension("rejected.mp4")){eprintln!("  failed to archive clip: {err}");}
                                    return (i,None);
                                }
                                Err(err)=>eprintln!("  scene {i}: clip review unavailable ({err}); keeping clip"),
                                Ok(true)=>{}
                            }
                        }
                        (i,Some(path))
                    },
                    Err(e) => {
                        eprintln!("  scene {i}: writing clip failed ({e}); using still");
                        (i, None)
                    }
                },
                Err(e) => {
                    eprintln!("  scene {i}: video generation failed ({e}); using still");
                    (i, None)
                }
            }
        })
        .buffer_unordered(MAX_CONCURRENT)
        .collect()
        .await;

    // Re-index the unordered results back into a per-scene vector (default `None` = still).
    let mut out = vec![None; scenes.len()];
    for (i, clip) in made {
        out[i] = clip;
    }
    out
}

/// A targeted edit produces a separate candidate without replacing the approved clip.
pub async fn edit(
    or: &OpenRouter,
    cfg: &Config,
    cli: &crate::Cli,
    dir: &Path,
    index: usize,
    prompt: &str,
) -> anyhow::Result<()> {
    use anyhow::ensure;
    use base64::Engine;
    ensure!(
        cfg.video_provider == VideoProvider::Openrouter
            && or.video_model == "google/gemini-omni-1.2-flash",
        "clip editing requires --video-model google/gemini-omni-1.2-flash via OpenRouter"
    );
    ensure!(!prompt.trim().is_empty(), "empty edit instruction");
    let path = dir.join(format!("scene-{index:02}.mp4"));
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected a regular clip file"
    );
    let destination = path.with_extension("edited.mp4");
    ensure!(
        !destination.try_exists()?,
        "move the existing edit before requesting another one"
    );
    let duration = crate::ffmpeg::duration_s(&path)?;
    ensure!(
        (2.95..=15.05).contains(&duration),
        "Omni edits require a 3–15 second clip"
    );
    let seconds = snap_duration(&or.video_model, duration);
    let cost = crate::config::CostEstimate {
        script: 0.,
        narration: 0.,
        images: 0.,
        music: 0.,
        video: seconds as f64
            * crate::config::video_cost_per_second(&or.video_model, &cfg.video_resolution),
    };
    if crate::enforce_cost_guard(cli, cfg, &cost)? {
        return Ok(());
    }
    ensure!(
        !cfg.api_key.is_empty(),
        "clip editing requires OPENROUTER_API_KEY"
    );
    let data = base64::engine::general_purpose::STANDARD.encode(std::fs::read(path)?);
    let url = format!("data:video/mp4;base64,{data}");
    let bytes = or
        .generate_video(
            prompt,
            openrouter::VideoSource::Edit(&url),
            seconds,
            &cfg.video_resolution,
        )
        .await?;
    let tmp = destination.with_extension("part.mp4");
    std::fs::write(&tmp, bytes)?;
    crate::ffmpeg::duration_s(&tmp)?;
    std::fs::rename(tmp, &destination)?;
    println!("✓ done: {}", destination.display());
    Ok(())
}

/// Assemble the motion prompt for one clip. Pure (no I/O) so the composition is unit-testable.
///
/// The scriptwriter's per-scene `motion_prompt` (written with full story context) leads when
/// present; the identity/no-text lock, the canonical entity descriptions, and the narration beat
/// follow so Veo has the same textual anchors the image model had — the first frame alone can be
/// ambiguous about who is who and what moment this is.
fn build_video_prompt(scene: &Scene, characters: &[Entity], locations: &[Entity]) -> String {
    let mut prompt = if scene.motion_prompt.trim().is_empty() {
        String::from(DEFAULT_MOTION)
    } else {
        format!("Animate this image. {}", scene.motion_prompt.trim())
    };

    prompt.push_str(
        " Keep every person's face, hair, build, and clothing and the entire setting \
         EXACTLY as in the first frame — do not change identities, wardrobe, props, or \
         background, and do not add or remove people. Do NOT add any text, words, letters, \
         captions, subtitles, watermarks, logos, or timestamps anywhere in the frame — keep \
         the footage completely clean of overlaid graphics.",
    );

    // Canonical text locks — the same anchors the image prompts carry, so identity holds even
    // where the first frame is ambiguous (or was rejected and replaced by text-to-video).
    let cast: Vec<&Entity> = scene
        .cast_ids
        .iter()
        .filter_map(|id| characters.iter().find(|c| &c.id == id))
        .filter(|c| !c.description.trim().is_empty())
        .collect();
    if !cast.is_empty() {
        prompt.push_str(" People in this shot, keep EXACTLY consistent: ");
        for c in &cast {
            prompt.push_str(&format!("[{}] {}; ", c.id, c.description));
        }
    }
    if let Some(loc) = locations
        .iter()
        .find(|l| !scene.location_id.trim().is_empty() && l.id == scene.location_id)
    {
        if !loc.description.trim().is_empty() {
            prompt.push_str(&format!(
                " Setting, keep EXACTLY consistent: {}.",
                loc.description
            ));
        }
    }

    // The spoken beat this clip plays under: mood/pacing context, plus an explicit no-lip-sync
    // rule since the clip carries no model audio (our narration is mixed over it).
    if !scene.line.trim().is_empty() {
        prompt.push_str(&format!(
            " This shot plays under the narration: \"{}\". Match its mood and pacing. The \
             characters do not speak or mouth words.",
            scene.line.trim()
        ));
    }

    prompt.push_str(&format!(" Scene: {}", scene.image_prompt));
    prompt
}

/// Data URLs of the saved reference portraits for use as Veo "ingredients". The pinned primary
/// photo comes first, followed by this scene's cast portraits in cast order. Missing and duplicate
/// files are skipped silently — a no-consistency run has none, and the fallback then simply goes
/// unanchored as before.
fn character_reference_urls(scene: &Scene, dir: &Path) -> Vec<String> {
    let mut references = Vec::with_capacity(MAX_REFERENCE_IMAGES);
    let paths = std::iter::once(dir.join("character-ref.jpg")).chain(
        scene
            .cast_ids
            .iter()
            .map(|id| dir.join(format!("character-{}.jpg", images::slug(id)))),
    );

    for path in paths {
        if let Ok(bytes) = std::fs::read(path) {
            if !references.contains(&bytes) {
                references.push(bytes);
            }
            if references.len() == MAX_REFERENCE_IMAGES {
                break;
            }
        }
    }

    references
        .iter()
        .map(|bytes| openrouter::data_url_from_image(bytes))
        .collect()
}

/// The clip lengths a video model accepts: a discrete list (Veo: 4/6/8s only) or an integer
/// range (Wan/Seedance/Kling take flexible durations).
pub enum ClipLengths {
    Discrete(&'static [u32]),
    Range { min: u32, max: u32 },
}

/// Per-model clip-length capability (July 2026 OpenRouter catalog). Unknown models get Veo's
/// conservative discrete set — every provider in the catalog accepts those lengths.
pub fn clip_lengths(model: &str) -> ClipLengths {
    if model == "local/minimax-h3" {
        ClipLengths::Discrete(&[5, 10])
    } else if model.starts_with("google/gemini-omni") {
        ClipLengths::Range { min: 3, max: 15 }
    } else if model == "bytedance/seedance-2.5-flash" {
        ClipLengths::Range { min: 4, max: 30 }
    } else if model.contains("wan-2.6") || model.contains("seedance") {
        ClipLengths::Range { min: 2, max: 15 }
    } else if model.contains("kling") {
        ClipLengths::Range { min: 3, max: 15 }
    } else {
        // Veo (and anything unrecognized): 4/6/8s only.
        ClipLengths::Discrete(&[4, 6, 8])
    }
}

/// Seconds billed for a specific set of scene indices — those actually being generated after
/// existing clips are reused — so the cost estimate reflects only what will really be billed.
pub fn billed_seconds_for(model: &str, durations: &[f64], indices: &[usize]) -> u32 {
    indices
        .iter()
        .filter_map(|&i| durations.get(i))
        .map(|&d| snap_duration(model, d))
        .sum()
}

/// Round the scene's window *up* to the nearest clip length the model accepts, capped at its
/// maximum (a longer window is then covered by retiming in the render). Models with flexible
/// ranges get near-exact durations, so long-form scene windows aren't slow-motion-stretched.
fn snap_duration(model: &str, d: f64) -> u32 {
    // Round the (possibly fractional) window up to whole seconds, flooring at 0 to avoid a
    // negative-to-u32 wrap.
    let want = d.ceil().max(0.0) as u32;
    if model != "local/minimax-h3" {
        if let Some(supported) = crate::catalog::durations(model) {
            return supported
                .iter()
                .copied()
                .find(|&s| s >= want)
                .unwrap_or_else(|| *supported.last().unwrap());
        }
    }
    match clip_lengths(model) {
        ClipLengths::Discrete(supported) => supported
            .iter()
            .copied()
            .find(|&s| s >= want)
            .unwrap_or_else(|| *supported.last().unwrap()),
        ClipLengths::Range { min, max } => want.clamp(min, max),
    }
}

#[cfg(test)]
mod tests {
    use super::{build_video_prompt, character_reference_urls, snap_duration};
    use crate::model::{Entity, Scene};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scene(json: &str) -> Scene {
        serde_json::from_str(json).unwrap()
    }

    fn ent(id: &str, desc: &str) -> Entity {
        Entity {
            id: id.to_string(),
            description: desc.to_string(),
        }
    }

    #[test]
    fn snaps_to_supported_veo_durations() {
        const VEO: &str = "google/veo-3.1-lite";
        assert_eq!(snap_duration(VEO, 0.0), 4);
        assert_eq!(snap_duration(VEO, 3.2), 4);
        assert_eq!(snap_duration(VEO, 4.0), 4);
        assert_eq!(snap_duration(VEO, 4.1), 6); // 5s window -> 6, not the rejected 5
        assert_eq!(snap_duration(VEO, 6.0), 6);
        assert_eq!(snap_duration(VEO, 6.4), 8); // 7s window -> 8, not the rejected 7
        assert_eq!(snap_duration(VEO, 8.0), 8);
        assert_eq!(snap_duration(VEO, 20.0), 8); // capped at the model max
    }

    #[test]
    fn flexible_models_snap_to_near_exact_durations() {
        const WAN: &str = "alibaba/wan-2.6";
        assert_eq!(snap_duration(WAN, 9.3), 10); // near-exact, no 4/6/8 quantization
        assert_eq!(snap_duration(WAN, 20.0), 15); // clamped to Wan's 15s max
        assert_eq!(snap_duration(WAN, 1.0), 2); // floored at the model min
        assert_eq!(snap_duration("bytedance/seedance-2.0-fast", 12.2), 13);
        assert_eq!(snap_duration("kwaivgi/kling-v3.0-std", 1.0), 3);
        // Unknown models fall back to the conservative Veo set.
        assert_eq!(snap_duration("someone/other-video", 5.0), 6);
    }

    #[test]
    fn local_h3_uses_its_discovered_duration_family() {
        const H3: &str = "local/minimax-h3";
        assert_eq!(snap_duration(H3, 0.0), 5);
        assert_eq!(snap_duration(H3, 5.0), 5);
        assert_eq!(snap_duration(H3, 5.1), 10);
        assert_eq!(snap_duration(H3, 30.0), 10);
    }

    #[test]
    fn motion_prompt_leads_when_present_else_generic_default() {
        let with = scene(
            r#"{"line":"","image_prompt":"a dog on a path","motion_prompt":"slow push-in as the dog tilts its head"}"#,
        );
        let p = build_video_prompt(&with, &[], &[]);
        assert!(p.starts_with("Animate this image. slow push-in as the dog tilts its head"));
        assert!(!p.contains("subtle, natural motion")); // generic default replaced

        // Older script.json without motion_prompt → today's generic motion (resume compat).
        let without = scene(r#"{"line":"","image_prompt":"a dog on a path"}"#);
        let p = build_video_prompt(&without, &[], &[]);
        assert!(p.starts_with("Animate this image with subtle, natural motion"));
        // The identity/no-text lock survives in both.
        assert!(p.contains("EXACTLY as in the first frame"));
        assert!(p.contains("Do NOT add any text"));
    }

    #[test]
    fn prompt_carries_entity_locks_and_narration_beat() {
        let s = scene(
            r#"{"line":"Dexter sniffed the mitten.","image_prompt":"a sheltie on a snowy path",
                "cast_ids":["dexter","ghost"],"location_id":"garden"}"#,
        );
        let chars = vec![ent("dexter", "a SMALL Sheltie with a blue bandana")];
        let locs = vec![ent("garden", "a snowy garden path, cedar fence")];
        let p = build_video_prompt(&s, &chars, &locs);
        // Canonical locks for the entities present (unknown cast ids are skipped).
        assert!(p.contains("[dexter] a SMALL Sheltie with a blue bandana"));
        assert!(!p.contains("ghost"));
        assert!(p.contains("Setting, keep EXACTLY consistent: a snowy garden path, cedar fence"));
        // The narration beat, with the no-lip-sync rule.
        assert!(p.contains("narration: \"Dexter sniffed the mitten.\""));
        assert!(p.contains("do not speak or mouth words"));
        // The scene prompt lands last.
        assert!(p.trim_end().ends_with("Scene: a sheltie on a snowy path"));
    }

    #[test]
    fn prompt_omits_empty_context_blocks() {
        let s = scene(r#"{"line":"","image_prompt":"a city skyline"}"#);
        let p = build_video_prompt(&s, &[], &[]);
        assert!(!p.contains("People in this shot"));
        assert!(!p.contains("Setting, keep EXACTLY"));
        assert!(!p.contains("plays under the narration"));
    }

    #[test]
    fn character_references_prioritize_pinned_photo_and_deduplicate() {
        let dir = std::env::temp_dir().join(format!(
            "reelmaestro_video_references_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("character-ref.jpg"), b"pinned").unwrap();
        std::fs::write(dir.join("character-primary.jpg"), b"pinned").unwrap();
        std::fs::write(dir.join("character-secondary.jpg"), b"secondary").unwrap();
        std::fs::write(dir.join("character-third.jpg"), b"third").unwrap();
        std::fs::write(dir.join("character-fourth.jpg"), b"fourth").unwrap();

        let s = scene(
            r#"{"line":"","image_prompt":"","cast_ids":["primary","secondary","third","fourth"]}"#,
        );
        let references = character_reference_urls(&s, &dir);

        assert_eq!(references.len(), 3);
        assert_eq!(
            references[0],
            crate::openrouter::data_url_from_image(b"pinned")
        );
        assert_eq!(
            references[1],
            crate::openrouter::data_url_from_image(b"secondary")
        );
        assert_eq!(
            references[2],
            crate::openrouter::data_url_from_image(b"third")
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}
