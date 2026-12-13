// Copyright 2026 Spunky Tensor
// SPDX-License-Identifier: Apache-2.0

//! Render aligned background stems. Narration, overall gain and ducking belong to assembly.

use std::{
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

use crate::{director::Beat, openrouter::OpenRouter};

const RATE: usize = 48000;

struct Cue<'a> {
    start: usize,
    end: usize,
    music: &'a str,
    ambience: &'a str,
    effect: &'a str,
    percent: u8,
}

fn contains(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
}

fn gain(direction: &str) -> f32 {
    let text = direction.to_lowercase();
    if text == "silence" {
        0.0
    } else if contains(&text, &["quiet", "sparse", "soft", "subtle", "hush"]) {
        0.44
    } else if contains(&text, &["build", "peak", "swell", "intense", "climax"]) {
        1.0
    } else {
        0.78
    }
}

fn cached(cache: &Path, recipe: &str) -> PathBuf {
    let digest = Sha256::digest(recipe.as_bytes());
    let key: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    cache.join(format!("{key}.wav"))
}

async fn score_source(or: &OpenRouter, cues: &[Cue<'_>], cache: &Path) -> Result<PathBuf> {
    let mut prompt = String::from("Compose one continuous cinematic instrumental underscore for narration. No speech, singing or lyrics. Follow this timeline in seconds, carrying a common motif across transitions:\n");
    for cue in cues {
        writeln!(
            prompt,
            "{:.3}-{:.3}: {}",
            cue.start as f64 / RATE as f64,
            cue.end as f64 / RATE as f64,
            cue.music
        )?;
    }
    fs::create_dir_all(cache)?;
    let path = cached(cache, &format!("{}\n{prompt}", or.music_model));
    if !path.try_exists()? {
        // Don't let concurrent projects pay twice for the same miss. Never retry a failed call.
        let lock = fs::File::create(path.with_extension("lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).context("score generation already in progress")?;
        if !path.try_exists()? {
            let track = or
                .generate_music(&prompt)
                .await
                .context("OpenRouter score generation failed; not retrying")?;
            let tmp = path.with_extension("part.wav");
            fs::write(&tmp, track.bytes)?;
            ensure!(
                crate::ffmpeg::duration_s(&tmp)? > 0.0,
                "empty generated score"
            );
            fs::rename(tmp, &path)?;
        }
    }
    Ok(path)
}

fn ffmpeg() -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-v", "error", "-y"]);
    cmd
}

fn save(cmd: &mut Command, path: &Path) -> Result<()> {
    let tmp = path.with_extension(format!("{}.part.wav", std::process::id()));
    let output = cmd
        .args(["-ar", "48000", "-ac", "2", "-c:a", "pcm_s16le"])
        .arg(&tmp)
        .output()
        .context("launch ffmpeg for soundscape")?;
    if !output.status.success() {
        let _ = fs::remove_file(tmp);
        anyhow::bail!(
            "rendering {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fs::rename(tmp, path)?;
    Ok(())
}

/// The director supplies descriptions, never filter expressions or arbitrary file paths.
fn sound(cache: &Path, description: &str, ambient: bool) -> Result<PathBuf> {
    if let Some(name) = description.strip_prefix("local:") {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "invalid local sound name"
        );
        let path = cache.join("sounds").join(format!("{name}.wav"));
        ensure!(path.is_file(), "missing local sound: {}", path.display());
        return Ok(path);
    }
    let text = description.to_lowercase();
    let recipe = if ambient {
        if contains(&text, &["rain", "water", "surf", "ocean"]) {
            "anoisesrc=c=pink:s=7:d=12,highpass=f=320,tremolo=f=0.2:d=0.35"
        } else if contains(&text, &["city", "traffic", "engine", "rumble"]) {
            "anoisesrc=c=brown:s=13:d=12,lowpass=f=280,tremolo=f=0.3:d=0.4"
        } else {
            "anoisesrc=c=pink:s=19:d=12,lowpass=f=1100,tremolo=f=0.17:d=0.65"
        }
    } else if contains(&text, &["bell", "ping", "chime", "spark"]) {
        "aevalsrc=(0.4*sin(2*PI*880*t)+0.17*sin(2*PI*1320*t))*exp(-4*t):s=48000:d=1.5"
    } else if contains(&text, &["click", "snap", "tick", "step", "tap"]) {
        "anoisesrc=c=white:s=29:d=0.09,lowpass=f=3800,afade=t=out:d=0.09"
    } else if contains(
        &text,
        &["sweep", "swoosh", "whoosh", "wind", "rise", "riser"],
    ) {
        "anoisesrc=c=white:s=31:d=0.8,bandpass=f=1300:w=900:t=h,afade=d=0.5,afade=t=out:st=0.5:d=0.3"
    } else {
        // Falling pitch and a short sub tail for hits and transitions.
        "aevalsrc=0.8*sin(2*PI*(55*t+9*(1-exp(-25*t))))*exp(-6*t):s=48000:d=1"
    };
    let path = cached(cache, recipe);
    if !path.try_exists()? {
        fs::create_dir_all(cache)?;
        save(ffmpeg().args(["-f", "lavfi", "-i", recipe]), &path)?;
    }
    Ok(path)
}

#[derive(Clone, Copy)]
enum Stem<'a> {
    Score(&'a Path),
    Ambience,
    Effects,
}

// Move the bed, never the narrated edit. Choose a single offset (0–250 ms)
// that puts the strongest musical attacks on audible scene boundaries.
fn score_offset(path: &Path, cues: &[Cue<'_>]) -> Result<usize> {
    let cuts: Vec<_> = cues
        .iter()
        .skip(1)
        .filter(|c| gain(c.music) > 0.)
        .map(|c| c.start / (RATE / 100))
        .collect();
    let Some(last) = cuts.last() else {
        return Ok(0);
    };
    let audio = ffmpeg()
        .args(["-stream_loop", "-1", "-i"])
        .arg(path)
        .args([
            "-t",
            &(0.3 + *last as f64 / 100.).to_string(),
            "-vn",
            "-ac",
            "1",
            "-ar",
            "2000",
            "-f",
            "s16le",
            "-",
        ])
        .output()?;
    ensure!(audio.status.success(), "could not analyze musical accents");
    let levels: Vec<u64> = audio
        .stdout
        .chunks_exact(40)
        .map(|block| {
            block
                .chunks_exact(2)
                .map(|v| u64::from(i16::from_le_bytes([v[0], v[1]]).unsigned_abs()))
                .sum()
        })
        .collect();
    let mut best = (0, 0);
    for offset in 0..=25 {
        let strength = cuts
            .iter()
            .map(|cut| cut + offset)
            .filter(|&i| i > 0 && i < levels.len())
            .map(|i| levels[i].saturating_sub(levels[i - 1]))
            .sum::<u64>();
        if strength > best.0 {
            best = (strength, offset);
        }
    }
    Ok(best.1 * (RATE / 100))
}

/// Concatenate exact sample ranges, padding short hits with silence. Loop beds, not hits.
fn stem(dir: &Path, cache: &Path, cues: &[Cue<'_>], kind: Stem<'_>) -> Result<Option<PathBuf>> {
    let mut cmd = ffmpeg();
    let mut graph = String::new();
    let mut inputs = 0;
    let mut labels = String::new();
    let count = cues.len();
    if let Stem::Score(path) = kind {
        let shift = score_offset(path, cues)?;
        cmd.args(["-stream_loop", "-1", "-i"]).arg(path);
        inputs += 1;
        write!(
            graph,
            "[0:a]aresample={RATE},atrim=start_sample={shift},asetpts=PTS-STARTPTS,asplit={count}"
        )?;
        for i in 0..count {
            write!(graph, "[m{i}]")?;
        }
        graph.push(';');
    }
    for (i, cue) in cues.iter().enumerate() {
        let len = cue.end - cue.start;
        let (offset, volume, fade) = match kind {
            Stem::Score(_) => {
                write!(
                    graph,
                    "[m{i}]atrim=start_sample={}:end_sample={},asetpts=PTS-STARTPTS,",
                    cue.start, cue.end
                )?;
                // Only fade at silence boundaries; keep the musical phrase intact across cuts.
                let fade = (RATE / 8).min(len / 2);
                if i > 0 && gain(cues[i - 1].music) == 0.0 {
                    write!(graph, "afade=ns={fade},")?;
                }
                if i + 1 < count && gain(cues[i + 1].music) == 0.0 {
                    write!(graph, "afade=t=out:ss={}:ns={fade},", len - fade)?;
                }
                (0, gain(cue.music), 0)
            }
            Stem::Ambience | Stem::Effects => {
                let ambient = matches!(kind, Stem::Ambience);
                let (description, offset, volume, fade) = if ambient {
                    (cue.ambience, 0, 0.52, RATE / 5)
                } else {
                    // A hit marked 100% needs a short audible tail before the cut.
                    let offset = (len as f64 * f64::from(cue.percent) / 100.0).round() as usize;
                    (
                        cue.effect,
                        offset.min(len - (RATE / 15).min(len / 2)),
                        0.85,
                        RATE / 100,
                    )
                };
                if description.is_empty() || description.eq_ignore_ascii_case("silence") {
                    write!(
                        graph,
                        "anullsrc=r={RATE}:cl=stereo,atrim=end_sample={len}[b{i}];"
                    )?;
                    write!(labels, "[b{i}]")?;
                    continue;
                }
                let path = if ambient && description == "clip" {
                    dir.join(format!("scene-{i:02}.mp4"))
                } else {
                    sound(cache, description, ambient)?
                };
                if ambient {
                    cmd.args(["-stream_loop", "-1"]);
                }
                cmd.arg("-i").arg(path);
                write!(graph, "[{inputs}:a]aresample={RATE},aformat=channel_layouts=stereo,atrim=end_sample={},asetpts=PTS-STARTPTS,", len-offset)?;
                inputs += 1;
                (offset, volume, fade.min((len - offset) / 2))
            }
        };
        if fade > 0 {
            if matches!(kind, Stem::Ambience) {
                write!(graph, "afade=ns={fade},")?;
            }
            write!(graph, "afade=t=out:ss={}:ns={fade},", len - offset - fade)?;
        }
        write!(
            graph,
            "volume={volume},adelay={offset}S:all=1,apad=whole_len={len}[b{i}];"
        )?;
        write!(labels, "[b{i}]")?;
    }
    if inputs == 0 {
        return Ok(None);
    }
    write!(graph, "{labels}concat=n={count}:v=0:a=1[out]")?;
    let path = dir.join(match kind {
        Stem::Score(_) => "score.wav",
        Stem::Ambience => "ambience.wav",
        Stem::Effects => "effects.wav",
    });
    save(
        cmd.args(["-filter_complex", &graph, "-map", "[out]"]),
        &path,
    )?;
    Ok(Some(path))
}

fn mix(dir: &Path, stems: &[PathBuf]) -> Result<Option<PathBuf>> {
    if stems.is_empty() {
        return Ok(None);
    }
    let mut cmd = ffmpeg();
    for stem in stems {
        cmd.arg("-i").arg(stem);
    }
    let graph = format!(
        "amix=inputs={}:normalize=0,alimiter=limit=0.95:level=false:latency=true",
        stems.len()
    );
    let path = dir.join("soundscape.wav");
    save(cmd.args(["-filter_complex", &graph]), &path)?;
    Ok(Some(path))
}

#[allow(clippy::too_many_arguments)]
pub async fn render(
    or: &OpenRouter,
    dir: &Path,
    beats: &[Beat],
    durations: &[f64],
    music: Option<&Path>,
    score: bool,
    effects: bool,
    cache: &Path,
) -> Result<Option<PathBuf>> {
    ensure!(
        beats.len() == durations.len(),
        "soundscape beat count mismatch"
    );
    let mut cues = Vec::new();
    let mut elapsed = 0.0;
    let mut start = 0;
    for (beat, seconds) in beats.iter().zip(durations) {
        elapsed += seconds;
        let end = (elapsed * RATE as f64).round() as usize;
        ensure!(
            elapsed.is_finite()
                && end > start + 1
                && end <= u32::MAX as usize / 4
                && beat.effect_percent <= 100,
            "invalid soundscape timing"
        );
        cues.push(Cue {
            start,
            end,
            music: beat.music.trim(),
            ambience: beat.ambience.trim(),
            effect: beat.effect.trim(),
            percent: beat.effect_percent,
        });
        start = end;
    }
    let mut stems = Vec::new();
    if effects {
        stems.extend(stem(dir, cache, &cues, Stem::Ambience)?);
        stems.extend(stem(dir, cache, &cues, Stem::Effects)?);
    }
    let mut generated = None;
    if cues.iter().any(|cue| gain(cue.music) > 0.0) {
        if music.is_none() && score {
            generated = Some(score_source(or, &cues, cache).await?);
        }
        if let Some(path) = music.or(generated.as_deref()) {
            stems.extend(stem(dir, cache, &cues, Stem::Score(path))?);
        }
    }
    let mixed = mix(dir, &stems)?;
    if let Some(source) = generated {
        // Resume needs the unprocessed score, never a bed with effects already baked in.
        let tmp = dir.join("music.part.wav");
        fs::copy(source, &tmp)?;
        fs::rename(tmp, dir.join("music.wav"))?;
    }
    Ok(mixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_names_cannot_reference_other_paths() {
        for name in ["local:", "local:../track", "local:/absolute", "local:x.wav"] {
            assert!(sound(Path::new("."), name, false).is_err());
        }
    }

    #[test]
    #[ignore = "requires ffmpeg and ffprobe"]
    fn soundscape_smoke() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("reelmaestro-soundscape-{}", std::process::id()));
        let cache = dir.join("cache");
        fs::create_dir_all(cache.join("sounds"))?;
        let source = sound(&cache, "bell", false)?;
        assert_eq!(source, sound(&cache, "chime", false)?);
        fs::copy(&source, cache.join("sounds/chime.wav"))?;
        let cues = [
            Cue {
                start: 0,
                end: RATE,
                music: "build",
                ambience: "rain",
                effect: "",
                percent: 0,
            },
            Cue {
                start: RATE,
                end: RATE * 2,
                music: "Silence",
                ambience: "",
                effect: "local:chime",
                percent: 50,
            },
            Cue {
                start: RATE * 2,
                end: RATE * 3,
                music: "quiet",
                ambience: "city",
                effect: "whoosh",
                percent: 0,
            },
        ];
        let mut stems = Vec::new();
        let pulse = dir.join("pulse.wav");
        save(
            ffmpeg().args(["-f", "lavfi", "-i", "sine=f=220:d=1,adelay=2120:all=1"]),
            &pulse,
        )?;
        let shift = score_offset(&pulse, &cues)?;
        assert!(
            (RATE / 10..=RATE * 14 / 100).contains(&shift),
            "{shift} samples"
        );
        for kind in [Stem::Score(&source), Stem::Ambience, Stem::Effects] {
            stems.push(stem(&dir, &cache, &cues, kind)?.unwrap());
        }
        let mixed = mix(&dir, &stems)?.unwrap();
        for path in stems.iter().chain([&mixed]) {
            assert!((crate::ffmpeg::duration_s(path)? - 3.0).abs() < 0.001);
        }
        let samples = ffmpeg()
            .arg("-i")
            .arg(mixed)
            .args(["-ac", "1", "-f", "s16le", "-"])
            .output()?
            .stdout;
        let audible = |from: usize, to: usize| samples[from * 2..to * 2].iter().any(|b| *b != 0);
        assert!(audible(0, RATE));
        assert!(!audible(RATE, RATE * 3 / 2));
        assert!(audible(RATE * 3 / 2, RATE * 2));
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
