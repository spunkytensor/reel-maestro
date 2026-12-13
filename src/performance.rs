// Copyright 2026 Spunky Tensor
// SPDX-License-Identifier: Apache-2.0

//! Directed, individually reusable Gemini takes. Only the spoken text is respelled;
//! the local aligner always receives the original script for captions and cuts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::director::Beat;
use crate::model::{Script, WordTiming};
use crate::openrouter::OpenRouter;
use crate::{ffmpeg, transcribe, tts};

const VOICES: &[&str] = &[
    "Kore",
    "Puck",
    "Aoede",
    "Charon",
    "Zephyr",
    "Fenrir",
    "Leda",
    "Orus",
    "Callirrhoe",
    "Autonoe",
    "Enceladus",
    "Iapetus",
    "Umbriel",
    "Algieba",
    "Despina",
    "Erinome",
    "Algenib",
    "Rasalgethi",
    "Laomedeia",
    "Achernar",
    "Alnilam",
    "Schedar",
    "Gacrux",
    "Pulcherrima",
    "Achird",
    "Zubenelgenubi",
    "Vindemiatrix",
    "Sadachbia",
    "Sadaltager",
    "Sulafat",
];

pub fn check_model(model: &str) -> Result<()> {
    ensure!(
        model.starts_with("google/gemini-") && model.contains("tts"),
        "voice acting requires an OpenRouter Gemini TTS model, got {model}"
    );
    Ok(())
}

// Resolve hash collisions in ID order, not appearance order, so moving scenes
// doesn't recast the speakers or invalidate the take cache.
fn cast<'a>(
    narrator: &'a str,
    speakers: impl Iterator<Item = &'a str>,
) -> Result<BTreeMap<&'a str, &'a str>> {
    let mut voices = BTreeMap::from([("narrator", narrator)]);
    for speaker in speakers.collect::<BTreeSet<_>>() {
        if speaker == "narrator" {
            continue;
        }
        let start = Sha256::digest(speaker.as_bytes())[0] as usize % VOICES.len();
        let voice = VOICES
            .iter()
            .copied()
            .cycle()
            .skip(start)
            .take(VOICES.len())
            .find(|v| !voices.values().any(|used| used.eq_ignore_ascii_case(v)))
            .context("not enough distinct Gemini voices for the cast")?;
        voices.insert(speaker, voice);
    }
    Ok(voices)
}

type Dictionary = BTreeMap<String, String>;

fn dictionary(dir: &Path) -> Result<Dictionary> {
    let path = dir.join("pronunciations.json");
    if !path.try_exists()? {
        return Ok(Dictionary::new());
    }
    read_dictionary(&path)
}

pub fn read_dictionary(path: &Path) -> Result<Dictionary> {
    let entries: Dictionary = serde_json::from_slice(&fs::read(path)?).with_context(|| {
        format!(
            "expected a spelling-to-pronunciation object in {}",
            path.display()
        )
    })?;
    ensure!(
        entries.iter().all(|(k, v)| !k.is_empty()
            && !k.contains(char::is_whitespace)
            && !v.trim().is_empty()),
        "pronunciations.json requires single-word keys and nonempty spoken forms"
    );
    Ok(entries)
}

fn respell(line: &str, entries: &Dictionary) -> String {
    if entries.is_empty() {
        return line.to_owned();
    }
    line.split_whitespace()
        .map(|word| {
            let core = word.trim_matches(|c: char| !c.is_alphanumeric());
            if let Some(exact) = entries.get(word) {
                exact.clone()
            } else if let Some(spoken) = entries.get(core) {
                word.replacen(core, spoken, 1)
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn take_name(model: &str, voice: &str, line: &str, delivery: &str) -> String {
    let key = serde_json::to_vec(&[model, voice, line, delivery]).expect("string array");
    let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(key));
    format!("{digest}.pcm")
}

/// One beat per scene, with a real post-line pause in milliseconds (independent of tempo).
pub async fn narrate(
    or: &OpenRouter,
    cfg: &Config,
    script: &Script,
    beats: &[Beat],
    dir: &Path,
    cache: &Path,
    speed: f64,
) -> Result<Vec<WordTiming>> {
    check_model(&or.tts_model)?;
    ensure!(
        !beats.is_empty() && beats.len() == script.scenes.len(),
        "expected one voice beat per scene"
    );
    ensure!((0.5..=2.0).contains(&speed), "invalid narration speed");
    ensure!(
        script.scenes.iter().all(|s| !s.line.trim().is_empty())
            && script
                .scenes
                .iter()
                .flat_map(|s| s.line.split_whitespace())
                .eq(script.narration.split_whitespace()),
        "voice acting requires scene lines that reproduce the narration"
    );
    let voices = cast(&or.voice, beats.iter().map(|b| b.speaker.as_str()))?;
    let entries = dictionary(dir)?;
    fs::create_dir_all(cache)?;
    fs::create_dir_all(dir)?;
    let scratch = dir.join(format!(".performance-{}", std::process::id()));
    fs::create_dir(&scratch)?;
    let mut parts = Vec::new();
    let mut words = Vec::new();
    let mut offset = 0.0;
    for (i, (scene, beat)) in script.scenes.iter().zip(beats).enumerate() {
        let voice = voices[beat.speaker.as_str()];
        let spoken = respell(&scene.line, &entries);
        let delivery = beat.delivery.trim();
        let name = take_name(&or.tts_model, voice, &spoken, delivery);
        let cached = cache.join(&name);
        let hit = cached.try_exists()?;
        let raw = if hit {
            cached.clone()
        } else {
            let pcm = or
                .directed_pcm(&spoken, voice, delivery)
                .await
                .with_context(|| format!("voice take {} ({voice})", i + 1))?;
            let temp = cache.join(format!(".{name}.{}", std::process::id()));
            fs::write(&temp, pcm)?;
            temp
        };
        let size = fs::metadata(&raw)?.len();
        ensure!(
            size > 0 && size % 2 == 0,
            "invalid voice take: {}",
            raw.display()
        );
        let timing = scratch.join(format!("{name}.wav"));
        let part = format!("part-{i}.wav");
        tts::stage_take(&raw, &timing, &scratch.join(&part), speed, beat.pause_ms)?;
        let duration = ffmpeg::duration_s(&timing)?;
        ensure!(
            duration.is_finite() && duration > 0.0,
            "empty voice take {}",
            i + 1
        );
        let timed = transcribe::word_timings(
            cfg,
            &timing,
            &scene.line,
            &scratch.join("words.json"),
            speed,
        )?;
        if timed.coverage < crate::MIN_TTS_COVERAGE {
            eprintln!(
                "  warning: voice take {} may be truncated ({:.0}% coverage)",
                i + 1,
                timed.coverage * 100.0
            );
            if !hit {
                fs::remove_file(&raw)?;
            }
        } else if !hit {
            fs::rename(&raw, &cached)?;
        }
        for mut word in timed.words {
            word.start_s = offset + word.start_s.clamp(0.0, duration);
            word.end_s = offset + word.end_s.clamp(0.0, duration);
            words.push(word);
        }
        offset += duration + f64::from(beat.pause_ms) / 1000.0;
        parts.push(part);
        fs::remove_file(timing)?;
    }
    ffmpeg::concat_audio(&scratch, &parts, "audio.mp3")?;
    fs::write(
        scratch.join("words.json"),
        serde_json::to_vec_pretty(&words)?,
    )?;
    for file in ["audio.mp3", "words.json"] {
        fs::rename(scratch.join(file), dir.join(file))?;
    }
    fs::remove_dir_all(scratch)?;
    Ok(words)
}

/// Compare three stock voices with the same direction and a short, identical script.
pub async fn audition(or: &OpenRouter, line: &str, dir: &Path) -> Result<()> {
    check_model(&or.tts_model)?;
    let sample: String = line.trim().chars().take(180).collect();
    ensure!(!sample.is_empty(), "provide a nonempty audition line");
    let spoken = respell(&sample, &dictionary(dir)?);
    fs::create_dir_all(dir)?;
    let raw = dir.join(".audition.pcm");
    for voice in &VOICES[..3] {
        let pcm = or
            .directed_pcm(
                &spoken,
                voice,
                "Warm and conversational, building to a surprised finish.",
            )
            .await?;
        fs::write(&raw, pcm)?;
        let out = dir.join(format!("audition-{voice}.mp3"));
        ffmpeg::transcode_to_mp3(&raw, &out, true, 1.0)?;
        println!("  {voice}: {}", out.display());
    }
    fs::remove_file(raw)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recurring_voices_ignore_scene_order_and_exclude_narrator() {
        let a = cast("Kore", ["cat", "dog", "cat", "narrator"].into_iter()).unwrap();
        let b = cast("Kore", ["dog", "cat"].into_iter()).unwrap();
        assert_eq!(a, b);
        assert_eq!(a["narrator"], "Kore");
        assert_eq!(a.values().collect::<BTreeSet<_>>().len(), 3);
    }

    #[test]
    fn respelling_is_whole_word_non_recursive_and_preserves_punctuation() {
        let entries = Dictionary::from([
            ("SQL".into(), "sequel".into()),
            ("sequel".into(), "next".into()),
        ]);
        assert_eq!(
            respell("“SQL,” NoSQL sequel!", &entries),
            "“sequel,” NoSQL next!"
        );
    }

    #[test]
    #[ignore = "requires ffmpeg and ffprobe"]
    fn performance_smoke() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("voice-test-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let raw = dir.join("input.pcm");
        fs::write(&raw, vec![0u8; 48_000])?;
        let timing = dir.join("timing.wav");
        let parts = ["a.wav".to_string(), "b.wav".to_string()];
        tts::stage_take(&raw, &timing, &dir.join(&parts[0]), 1.0, 250)?;
        assert_eq!(ffmpeg::duration_s(&timing)?, 1.0);
        assert_eq!(ffmpeg::duration_s(&dir.join(&parts[0]))?, 1.25);
        tts::stage_take(&raw, &timing, &dir.join(&parts[1]), 1.5, 0)?;
        let second = ffmpeg::duration_s(&timing)?;
        assert!((0.6..0.75).contains(&second));
        ffmpeg::concat_audio(&dir, &parts, "audio.mp3")?;
        assert!((ffmpeg::duration_s(&dir.join("audio.mp3"))? - 1.25 - second).abs() < 0.1);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn cache_key_tracks_every_speech_parameter() {
        let original = take_name("m", "v", "say", "softly");
        assert_eq!(original, take_name("m", "v", "say", "softly"));
        assert_ne!(original, take_name("n", "v", "say", "softly"));
        assert_ne!(original, take_name("m", "w", "say", "softly"));
        assert_ne!(original, take_name("m", "v", "say softly", ""));
        assert_ne!(original, take_name("m", "v", "say", "loudly"));
    }
}
