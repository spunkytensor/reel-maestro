// Copyright 2026 Spunky Tensor
// SPDX-License-Identifier: Apache-2.0

//! Scene prompts -> canvas-sized JPEG stills (1080x1920 reels / 1920x1080 youtube). Runs
//! generations concurrently (bounded) and falls back to a solid placeholder frame so one bad
//! generation never kills the run.
//!
//! Consistency works by building a small set of shared **reference images** up front — one
//! portrait per recurring character and one establishing still per recurring location — then
//! conditioning each scene on the references for the entities it actually contains. The same
//! canonical text description is also injected into every scene featuring an entity, so even a
//! missing reference image still pins the unspecified details (hairstyle, sleeve length, decor).

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::Result;
use futures::stream::{self, StreamExt};
use image::{imageops, Rgb, RgbImage};
use serde::Deserialize;
use serde_json::json;

use crate::config::Canvas;
use crate::model::{Entity, Scene};
use crate::openrouter::{self, OpenRouter};

const MAX_CONCURRENT: usize = 4; // in-flight image generations — caps load on the API/our memory
const MAX_ATTEMPTS: usize = 3; // per-image retries before falling back to a placeholder
const MIN_ACCEPTABLE_SCORE: i64 = 60; // QA floor: below this, spend extra re-rolls trying to clear it
/// Absolute ceiling on scene candidates; validation never exceeds the user's requested budget.
const MAX_VALIDATE_ATTEMPTS: usize = 4;

/// A consistent photographic "house look" appended to every SCENE and poster prompt so the whole
/// reel reads as one real shoot rather than a set of independent AI stills. Kept OFF the reference
/// portraits/establishing shots, which we want clean and sharp for identity/decor anchoring.
const HOUSE_STYLE: &str = " Photographic style: shot on a full-frame camera with a 50mm lens, \
     natural realistic skin texture and pores, soft directional key lighting, shallow depth of \
     field with gentle background bokeh, true-to-life colour, subtle film grain; candid and \
     photojournalistic. Avoid plastic over-smoothed skin, waxy faces, oversaturation, and any CGI \
     or illustrated look.";

/// One attached reference image plus a human label of what it anchors. References are listed in
/// the prompt in the SAME order they're attached so the model can map each image to its identity.
#[derive(Clone)]
struct Reference {
    label: String,
    data_url: String,
}

/// Shared, read-only context for rendering one scene, bundled so the per-scene helper and the
/// two-phase fan-out don't pass a dozen positional args around.
struct SceneCtx<'a> {
    or: &'a OpenRouter,
    chars: &'a [Entity],
    /// Per-character reference image data URLs (one or more views per id).
    char_urls: &'a HashMap<String, Vec<String>>,
    loc_urls: &'a HashMap<String, String>,
    locations: &'a [Entity],
    forced_all: bool,
    /// Per-scene validation effort: `0` = off (one candidate, no judge); `N >= 2` = generate up to N
    /// candidates, judge each with the vision model, and keep the most consistent (re-rolling).
    validate: usize,
    /// Output canvas the stills are cropped/resized to.
    canvas: Canvas,
    dir: &'a Path,
}

/// The QA vision-judge's verdict on one candidate scene image.
#[derive(Deserialize)]
struct Verdict {
    /// True only if every consistency check passed.
    consistent: bool,
    /// 0–100 quality/consistency score (100 = perfect match).
    score: i64,
    /// Brief description of any problems found (empty when consistent).
    issues: String,
}

/// Return the image-generation budget for one scene. Validation off still generates one unjudged
/// candidate; otherwise, cap the configured validation budget without ever increasing it.
fn attempt_budget(validate: usize) -> usize {
    validate.clamp(1, MAX_VALIDATE_ATTEMPTS)
}

/// Generate one image per scene into `dir`, returning their paths in scene order.
///
/// When consistency is enabled, a shared reference image is built first for every recurring
/// character (a portrait) and location (an establishing still), and each scene is conditioned on
/// the references for the entities it lists (`cast_ids` / `location_id`) so people and places stay
/// the same across the reel.
// Eight loosely-related inputs with one call site; an options struct would add ceremony, not clarity.
#[allow(clippy::too_many_arguments)]
pub async fn generate(
    or: &OpenRouter,
    scenes: &[Scene],
    characters: &[Entity],
    locations: &[Entity],
    character_ref: Option<&Path>,
    consistency: bool,
    validate: usize,
    canvas: Canvas,
    dir: &Path,
    reuse_existing: bool,
) -> Result<Vec<PathBuf>> {
    let n = scenes.len();
    let missing = if reuse_existing {
        missing_scenes(dir, n)
    } else {
        (0..n).collect()
    };
    if reuse_existing {
        let reused = n - missing.len();
        if missing.is_empty() {
            println!("→ reusing {reused} preview image(s), regenerating 0 missing");
            return Ok((0..n)
                .map(|i| dir.join(format!("scene-{i:02}.jpg")))
                .collect());
        }
        let missing_labels: Vec<String> =
            missing.iter().map(|&i| format!("scene-{i:02}")).collect();
        println!(
            "→ reusing {reused} preview image(s), regenerating {} missing ({})",
            missing.len(),
            missing_labels.join(", ")
        );
    }

    // Build the shared, per-entity reference images once.
    let (effective_chars, char_urls, loc_urls, forced_all) = if consistency {
        build_references(
            or,
            characters,
            locations,
            character_ref,
            canvas,
            dir,
            reuse_existing,
        )
        .await
    } else {
        (Vec::new(), HashMap::new(), HashMap::new(), false)
    };
    let ctx = SceneCtx {
        or,
        chars: &effective_chars,
        char_urls: &char_urls,
        loc_urls: &loc_urls,
        locations,
        forced_all,
        validate,
        canvas,
        dir,
    };
    let ctx = &ctx;

    // Sequential same-location chaining. The first scene using each location is its "anchor",
    // rendered first; the location's other scenes are then conditioned on the anchor's ACTUAL
    // image so fine props (table surface, place settings, decor) propagate forward instead of
    // being reinvented — the establishing reference fixes the room, the anchor fixes the details.
    let anchor_of = location_anchors(scenes);
    let anchor_of = &anchor_of;
    // Phase 1 = scenes with no chain dependency: location-less scenes and each location's anchor.
    let is_phase1 = |i: usize| {
        let lid = scenes[i].location_id.trim();
        lid.is_empty() || anchor_of.get(lid) == Some(&i)
    };

    let mut out: Vec<Option<PathBuf>> = (0..n)
        .map(|i| {
            let path = dir.join(format!("scene-{i:02}.jpg"));
            reuse_existing.then_some(path).filter(|path| path.exists())
        })
        .collect();

    // Phase 1: anchors + location-less scenes, fully concurrent.
    let done1: Vec<(usize, PathBuf)> =
        stream::iter(missing.iter().copied().filter(|&i| is_phase1(i)))
            .map(|i| async move { (i, render_scene(ctx, i, &scenes[i], &[]).await) })
            .buffer_unordered(MAX_CONCURRENT)
            .collect()
            .await;
    for (i, p) in done1 {
        out[i] = Some(p);
    }

    // Read each location's rendered anchor back as a data URL to chain onto its remaining scenes.
    let mut anchor_url: HashMap<String, String> = HashMap::new();
    for (lid, &ai) in anchor_of {
        if let Some(Some(path)) = out.get(ai) {
            if let Ok(bytes) = std::fs::read(path) {
                anchor_url.insert(lid.clone(), openrouter::data_url_from_image(&bytes));
            }
        }
    }
    let anchor_url = &anchor_url;

    // Phase 2: each location's remaining scenes, conditioned on that location's anchor image.
    let done2: Vec<(usize, PathBuf)> = stream::iter(
        missing.iter().copied().filter(|&i| !is_phase1(i)),
    )
        .map(|i| async move {
            let location_id = scenes[i].location_id.trim();
            let chained: Vec<Reference> = match anchor_url.get(location_id) {
                Some(url) => vec![Reference {
                    label: "PRIOR PHOTO of this exact location — match its room, table surface, \
                            furniture, lighting, background, and overall layout. SEATING MUST \
                            STAY CONSISTENT: keep each recurring person who also appears here on \
                            the SAME side of the table / in the SAME position as in this photo \
                            (do NOT swap their left/right sides between scenes); seat any \
                            newly-added person in a remaining seat. Do not copy in any extra or \
                            ghost people who are not in the PERSON references above"
                        .to_string(),
                    data_url: url.clone(),
                }],
                None => {
                    eprintln!(
                        "  note: no rendered anchor for location \"{location_id}\"; scene {i} will rely on its text description"
                    );
                    Vec::new()
                }
            };
            (i, render_scene(ctx, i, &scenes[i], &chained).await)
        })
        .buffer_unordered(MAX_CONCURRENT)
        .collect()
        .await;
    for (i, p) in done2 {
        out[i] = Some(p);
    }

    out.into_iter()
        .enumerate()
        .map(|(i, path)| {
            path.ok_or_else(|| {
                anyhow::anyhow!("internal error: scene {i} was not rendered by either phase")
            })
        })
        .collect()
}

/// Return the zero-based scene indices whose stills are absent from a prior run directory.
pub(crate) fn missing_scenes(dir: &Path, n: usize) -> Vec<usize> {
    (0..n)
        .filter(|&i| !dir.join(format!("scene-{i:02}.jpg")).exists())
        .collect()
}

/// Render one scene to `scene-NN.jpg` and return its path. Conditions on the recurring entities it
/// contains (people + location references), plus any `chained` references (a same-location anchor).
/// Always leaves a usable file on disk — a placeholder if generation or saving fails.
async fn render_scene(
    ctx: &SceneCtx<'_>,
    i: usize,
    scene: &Scene,
    chained: &[Reference],
) -> PathBuf {
    let path = ctx.dir.join(format!("scene-{i:02}.jpg"));

    // Which recurring characters appear here: the scene's own ids, or — when the user pinned a
    // --character-ref but the script declared no characters — the forced protagonist in every scene.
    let ids: Vec<&str> = if ctx.forced_all {
        ctx.chars.iter().map(|c| c.id.as_str()).collect()
    } else {
        scene.cast_ids.iter().map(|s| s.as_str()).collect()
    };
    let people: Vec<&Entity> = ids
        .iter()
        .filter_map(|id| ctx.chars.iter().find(|c| c.id == *id))
        .collect();
    let location: Option<&Entity> = if scene.location_id.trim().is_empty() {
        None
    } else {
        ctx.locations.iter().find(|l| l.id == scene.location_id)
    };

    // Attach references in a stable order: each present person (every view), the location, then any
    // chained anchor. Each image is labeled so the model binds it to the right subject.
    let mut references: Vec<Reference> = Vec::new();
    for p in &people {
        if let Some(views) = ctx.char_urls.get(&p.id) {
            for (k, url) in views.iter().enumerate() {
                let label = if views.len() > 1 {
                    format!("{} — view {}", person_label(p), k + 1)
                } else {
                    person_label(p)
                };
                references.push(Reference {
                    label,
                    data_url: url.clone(),
                });
            }
        }
    }
    if let Some(loc) = location {
        if let Some(url) = ctx.loc_urls.get(&loc.id) {
            references.push(Reference {
                label: format!("LOCATION ({})", loc.description),
                data_url: url.clone(),
            });
        }
    }
    references.extend(chained.iter().cloned());

    let label = format!("scene {i}");
    // Per-scene validation: when `validate` is on, a vision judge scores each candidate and we keep
    // the most consistent, re-rolling within the requested candidate budget and stopping early on a
    // fully-consistent one. If the best so far is below the quality floor (a malformed or
    // badly-drifting frame), use the remaining requested re-rolls trying to clear it before
    // settling. `validate == 0` skips the judge (one candidate). A scene with no references is
    // still judged, on a reduced rubric (composition + anatomy/structure only) — a standalone
    // frame can be malformed too.
    let validate = ctx.validate >= 1;
    let max_attempts = attempt_budget(ctx.validate);
    let mut best: Option<(RgbImage, i64)> = None;
    let mut rerolled = false;
    for attempt in 1..=max_attempts {
        let Some(img) = generate_one(
            ctx.or,
            &scene.image_prompt,
            &people,
            location,
            &references,
            true,
            &scene.line,
            ctx.canvas,
            &label,
        )
        .await
        else {
            continue;
        };
        if !validate {
            best = Some((img, 0));
            break;
        }
        let Some(url) = jpeg_data_url(&img) else {
            // Can't encode this candidate to judge it — fall back to it only if we have nothing
            // better already in hand (never clobber a previously judged, higher-scoring candidate).
            if best.is_none() {
                best = Some((img, 0));
            }
            break;
        };
        match judge_scene(ctx.or, &url, &people, location, &references, &label).await {
            Some(v) => {
                if best.as_ref().map(|(_, s)| v.score > *s).unwrap_or(true) {
                    best = Some((img, v.score));
                }
                let best_score = best.as_ref().map(|(_, s)| *s).unwrap_or(0);
                if v.consistent {
                    break; // clean — stop spending
                }
                if attempt >= max_attempts {
                    break; // out of re-roll budget
                }
                // Otherwise re-roll within the requested budget. Below the floor, use every
                // remaining requested try chasing a clean frame.
                rerolled = true;
                let below_floor = best_score < MIN_ACCEPTABLE_SCORE;
                let ceiling = max_attempts;
                let why = if below_floor {
                    ", below quality floor"
                } else {
                    ""
                };
                eprintln!(
                    "  {label}: QA score {} ({}){}; re-roll {}/{}",
                    v.score, v.issues, why, attempt, ceiling
                );
            }
            None => {
                // Judge unavailable (non-fatal) — keep this candidate only if we have nothing
                // better, then stop re-rolling (no point paying while the judge is down).
                if best.is_none() {
                    best = Some((img, 0));
                }
                break;
            }
        }
    }

    let (img, kept_score) = match best {
        Some((im, s)) => (im, Some(s)),
        None => {
            eprintln!("  {label}: image generation failed after retries; using placeholder");
            (placeholder(i, ctx.canvas), None)
        }
    };
    // Surface the score we settled on (so a re-roll's outcome is visible), and warn loudly when even
    // the best candidate is below the quality floor — that frame may still carry a defect.
    if validate {
        if let Some(s) = kept_score {
            if s < MIN_ACCEPTABLE_SCORE {
                eprintln!(
                    "  {label}: kept QA score {s} (below quality floor {MIN_ACCEPTABLE_SCORE} after {max_attempts} tries; may still have a defect)"
                );
            } else if rerolled {
                eprintln!("  {label}: kept QA score {s}");
            }
        }
    }
    if let Err(e) = img.save(&path) {
        eprintln!("  {label}: saving image failed ({e}); writing placeholder");
        let _ = placeholder(i, ctx.canvas).save(&path);
    }
    path
}

/// Encode an in-memory image to a JPEG data URL (for sending a generated candidate back to the
/// vision judge). Returns `None` if encoding fails.
fn jpeg_data_url(img: &RgbImage) -> Option<String> {
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img.clone())
        .write_to(&mut buf, image::ImageFormat::Jpeg)
        .ok()?;
    Some(openrouter::data_url_from_image(&buf.into_inner()))
}

/// Build the judge's instruction text. Pure (no I/O) so the rubric selection is unit-testable.
/// With references attached the full continuity rubric applies; without them there is nothing to
/// compare against, so a reduced rubric checks only what a standalone frame can get wrong:
/// composition (single unified photo) and anatomical/structural soundness.
fn judge_instruction(
    people: &[&Entity],
    location: Option<&Entity>,
    has_references: bool,
) -> String {
    let mut instruction = if has_references {
        String::from(
        "The FIRST image is the CANDIDATE scene to check. The labeled images after it are the \
         references it must match. Verify ALL of: (a) each listed person matches their reference — \
         face, hair (incl. worn up/down), build, age, and full outfit including sleeve length; \
         (b) the setting matches the location for its FIXED elements only — decor, \
         architecture, furniture, built-in fixtures, wall-mounted items, materials, colour palette, \
         and lighting. Treat BOTH the LOCATION reference AND any PRIOR PHOTO of this location as \
         authoritative for these fixed elements — a PRIOR PHOTO often shows room details the clean \
         LOCATION reference omits: a shelf, bookshelf, wall art, light fixture, rug, or piece of \
         furniture that is clearly visible in EITHER reference must also appear (same place, same \
         form) in the candidate, so flag it when the candidate clearly drops, moves, or alters such \
         a fixed element. IGNORE transient/movable items (glasses, water levels, menus, plates, \
         cutlery, food, folded laundry, draped clothing) and the exact camera angle, framing, and \
         zoom — these naturally change between scenes and are NOT inconsistencies. If a PRIOR PHOTO \
         of this location is provided, the recurring people must ALSO keep the SAME seating/standing \
         arrangement as in it: flag a clear left/right SWAP of who is on which side, while still \
         allowing pure camera-angle or zoom differences; (c) the listed recurring \
         people are the FOCAL subjects, each matching \
         their reference, with none missing and no EXTRA featured/foreground person, and no ghosted, \
         faded, translucent, duplicated, merged, or cloned figures. Natural ambient BACKGROUND people \
         (other diners, pedestrians, a passing crowd) in a public setting are EXPECTED and are NOT a \
         violation — do not flag them; (d) it is a single unified photo (no split-screen/collage); \
         (e) the image is anatomically AND structurally sound — a HARD failure when it is not (set \
         consistent=false and a LOW score, below 50, even if identity, wardrobe, and setting \
         otherwise match): (i) the focal subject (person or animal) has intact, correct anatomy \
         (exactly one head with a normal face, the right number and form of eyes, limbs, hands, and \
         fingers, properly attached), with NO missing, extra, duplicated, fused, melted, distorted, \
         or garbled body parts (a headless or two-headed figure, a warped face, mangled hands); AND \
         (ii) the built structures and key objects in the scene (a bridge, path, stairs, building, \
         road, fence, furniture, vehicle) are physically coherent and plausible — connected, \
         self-supporting, and continuous, with NO floating, disjointed, broken, melted, warped, or \
         impossible geometry (e.g. a bridge or path that does not connect end to end, a slab \
         hovering with nothing under it, stairs leading nowhere, a structure that could not stand); \
         AND (iii) every subject is physically GROUNDED and supported by the surface it is on — its \
         feet/legs/body rest ON the ground, floor, or structure with correct contact and scale, NOT \
         floating, hovering, sunk into the surface, or perched off the EDGE of a surface with its \
         body or legs hanging unsupported in the air (e.g. an animal standing half off the side of a \
         narrow bridge); AND (iv) any device with a screen (monitor, laptop, phone, tablet, TV) is \
         physically coherent: its display is on ONE face only, the FRONT toward its user — flag as a \
         HARD failure a screen or glowing interface rendered on the BACK, side, or edge of the \
         device, a picture on a monitor's rear casing, and any floating, duplicated, or doubled \
         screen. Any legible-looking on-screen user interface, form, dashboard, app, web page, or \
         text is ALSO a failure here: real screens in a photo should read as a soft glow or an \
         out-of-focus blur, and the model renders literal UI/text as garbled gibberish. \
         Judge the structure's and subjects' OWN physical plausibility here, separately from whether \
         it matches the reference. \
         Judge ONLY what is visible: if a reference DETAIL is out of frame, cropped, occluded, or too \
         dark/small to make out (e.g. shoes hidden under a table, an earring, a hem), treat it as \
         not-shown and do NOT penalize it — flag a detail only when it is clearly visible AND \
         contradicts the reference. EXCEPTION: this not-shown leniency covers minor details only, NOT \
         a featured person's head. Every LISTED person is a focal subject and MUST have their head \
         within the frame: if a listed person's head or face is cut off by the frame edge (or \
         otherwise absent), that is a HARD failure (a headless/faceless featured character is a \
         broken composition and makes identity impossible to verify) — set consistent=false and a \
         LOW score (below 50), even though it is technically out of frame. ",
        )
    } else {
        // No references: nothing to compare identity/setting against, but a standalone frame can
        // still be malformed. Check only intrinsic soundness.
        String::from(
            "The image is a CANDIDATE scene to check on its own (there are no references to \
             compare against — do NOT judge identity or setting continuity). Verify ALL of: \
             (a) it is a single unified photo (no split-screen, diptych, collage, grid, or \
             multi-panel composition), with every figure fully and solidly rendered — no ghosted, \
             faded, translucent, duplicated, merged, or cloned figures; (b) the image is \
             anatomically AND structurally sound — a HARD failure when it is not (set \
             consistent=false and a LOW score, below 50): (i) every focal subject (person or \
             animal) has intact, correct anatomy (exactly one head with a normal face, the right \
             number and form of eyes, limbs, hands, and fingers, properly attached), with NO \
             missing, extra, duplicated, fused, melted, distorted, or garbled body parts; AND \
             (ii) the built structures and key objects in the scene (a bridge, path, stairs, \
             building, road, fence, furniture, vehicle) are physically coherent and plausible — \
             connected, self-supporting, and continuous, with NO floating, disjointed, broken, \
             melted, warped, or impossible geometry; AND (iii) every subject is physically \
             GROUNDED and supported by the surface it is on, NOT floating, hovering, sunk into \
             the surface, or perched unsupported off an edge; AND (iv) any device with a screen \
             (monitor, laptop, phone, tablet, TV) is physically coherent — its display is on the \
             FRONT face only. Flag as a HARD failure a screen or glowing interface on the BACK, \
             side, or edge of the device, a picture on a monitor's rear casing, a floating or \
             duplicated screen, and any legible-looking on-screen UI, form, dashboard, app, web \
             page, or text (real screens read as a soft glow or blur; literal UI/text renders as \
             garbled gibberish). Every featured person must also \
             have their whole head within the frame — a head cut off by the frame edge is a HARD \
             failure (set consistent=false and a LOW score, below 50). ",
        )
    };
    if !people.is_empty() {
        instruction.push_str("People who must appear: ");
        for p in people {
            instruction.push_str(&format!("[{}] {}; ", p.id, p.description));
        }
    }
    if let Some(loc) = location {
        instruction.push_str(&format!("Setting: {}. ", loc.description));
    }
    instruction.push_str(
        "Set consistent=true only if ALL checks pass. score is 0-100 (100 = perfect). issues = a \
         brief description of any problem, or empty when consistent.",
    );
    instruction
}

/// Ask the judge model (multimodal) whether a candidate scene matches its references — or, with
/// no references, whether it is intrinsically well-formed. Returns the verdict, or `None` if the
/// judge call fails (caller treats that as "keep the candidate").
async fn judge_scene(
    or: &OpenRouter,
    candidate_url: &str,
    people: &[&Entity],
    location: Option<&Entity>,
    references: &[Reference],
    label: &str,
) -> Option<Verdict> {
    let instruction = judge_instruction(people, location, !references.is_empty());

    let mut images = vec![(
        "CANDIDATE scene image (the one to check)".to_string(),
        candidate_url.to_string(),
    )];
    for r in references {
        images.push((format!("REFERENCE — {}", r.label), r.data_url.clone()));
    }

    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "consistent": { "type": "boolean" },
            "score": { "type": "integer" },
            "issues": { "type": "string" }
        },
        "required": ["consistent", "score", "issues"]
    });
    match or
        .judge_json::<Verdict>(
            "You are a strict visual-continuity checker for short-video scene images.",
            &instruction,
            &images,
            "verdict",
            schema,
        )
        .await
    {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("  {label}: QA judge unavailable ({e}); keeping candidate");
            None
        }
    }
}

/// Generate a custom cover/thumbnail image from `prompt`, conditioned on `references` (the
/// protagonist's portrait) and steered by the protagonist's canonical `description` so the
/// poster's cast matches the reel. Returns its path, or `None` if generation fails.
pub async fn generate_poster(
    or: &OpenRouter,
    prompt: &str,
    protagonist: &str,
    references: &[String],
    canvas: Canvas,
    dir: &Path,
) -> Option<PathBuf> {
    let person = Entity {
        id: "protagonist".to_string(),
        description: protagonist.to_string(),
    };
    let people: Vec<&Entity> = if protagonist.trim().is_empty() {
        Vec::new()
    } else {
        vec![&person]
    };
    let refs: Vec<Reference> = references
        .iter()
        .map(|url| Reference {
            label: person_label(&person),
            data_url: url.clone(),
        })
        .collect();
    let img = generate_one(or, prompt, &people, None, &refs, true, "", canvas, "poster").await?;
    let path = dir.join("poster.jpg");
    img.save(&path).ok()?;
    Some(path)
}

/// Label for a person reference, including its canonical description when present.
fn person_label(p: &Entity) -> String {
    if p.description.trim().is_empty() {
        format!("PERSON \"{}\"", p.id)
    } else {
        format!("PERSON \"{}\" ({})", p.id, p.description)
    }
}

/// Build the shared reference images for every recurring character and location. Returns the
/// effective character list (which may include a synthesized protagonist when a `--character-ref`
/// photo is given without any declared characters), the id→data-URL maps for characters and
/// locations, and whether the protagonist is forced into every scene.
async fn build_references(
    or: &OpenRouter,
    characters: &[Entity],
    locations: &[Entity],
    character_ref: Option<&Path>,
    canvas: Canvas,
    dir: &Path,
    reuse_existing: bool,
) -> (
    Vec<Entity>,
    HashMap<String, Vec<String>>,
    HashMap<String, String>,
    bool,
) {
    let mut effective: Vec<Entity> = characters.to_vec();
    let mut forced_all = false;
    // A user-pinned photo with no declared characters → one forced protagonist across all scenes.
    if character_ref.is_some() && effective.is_empty() {
        effective.push(Entity {
            id: "main".to_string(),
            description: String::new(),
        });
        forced_all = true;
    }

    let mut char_urls: HashMap<String, Vec<String>> = HashMap::new();
    for (i, c) in effective.iter().enumerate() {
        // The user photo overrides the FIRST character's reference; the rest are generated.
        let photo = if i == 0 { character_ref } else { None };
        match build_character_ref(or, c, photo, canvas, dir, reuse_existing).await {
            Some(urls) => {
                // Mirror the primary character to the legacy `character-ref.jpg` the poster reads.
                if i == 0 {
                    mirror_primary(dir, c, photo);
                }
                char_urls.insert(c.id.clone(), urls);
            }
            None => eprintln!(
                "  note: no reference for character \"{}\"; scenes will rely on its text description",
                c.id
            ),
        }
    }

    let mut loc_urls: HashMap<String, String> = HashMap::new();
    for l in locations {
        match build_location_ref(or, l, canvas, dir, reuse_existing).await {
            Some(url) => {
                loc_urls.insert(l.id.clone(), url);
            }
            None => eprintln!(
                "  note: no reference for location \"{}\"; scenes will rely on its text description",
                l.id
            ),
        }
    }

    (effective, char_urls, loc_urls, forced_all)
}

/// Copy the primary character's reference to `character-ref.jpg` (the name the poster step reads),
/// so the poster matches the reel's protagonist on both generated-portrait and `--character-ref` runs.
fn mirror_primary(dir: &Path, primary: &Entity, photo: Option<&Path>) {
    let legacy = dir.join("character-ref.jpg");
    let portrait = dir.join(format!("character-{}.jpg", slug(&primary.id)));
    if portrait.exists() {
        let _ = std::fs::copy(&portrait, &legacy);
    } else if let Some(p) = photo {
        let _ = std::fs::copy(p, &legacy);
    }
}

/// Produce a recurring character's reference portrait as a data URL: a user-supplied photo if
/// given, else a generated portrait from its canonical description. Saved as `character-<id>.jpg`.
async fn build_character_ref(
    or: &OpenRouter,
    entity: &Entity,
    photo: Option<&Path>,
    canvas: Canvas,
    dir: &Path,
    reuse_existing: bool,
) -> Option<Vec<String>> {
    let front_path = dir.join(format!("character-{}.jpg", slug(&entity.id)));
    let side_path = dir.join(format!("character-{}-b.jpg", slug(&entity.id)));
    let mut urls = if reuse_existing {
        std::fs::read(&front_path)
            .ok()
            .map(|bytes| vec![openrouter::data_url_from_image(&bytes)])
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if let Some(p) = photo {
        return if urls.is_empty() {
            match std::fs::read(p) {
                Ok(bytes) => Some(vec![openrouter::data_url_from_image(&bytes)]),
                Err(e) => {
                    eprintln!(
                        "  note: could not read --character-ref {}: {e}",
                        p.display()
                    );
                    None
                }
            }
        } else {
            if let Ok(bytes) = std::fs::read(&side_path) {
                urls.push(openrouter::data_url_from_image(&bytes));
            }
            Some(urls)
        };
    }

    if urls.is_empty() {
        println!(
            "  building character reference \"{}\": {}",
            entity.id, entity.description
        );
        let prompt = format!(
            "A clear, well-lit reference photograph of {}. Plain neutral background, \
             sharp focus, subject centered and fully visible.",
            entity.description
        );
        let front = generate_one(
            or,
            &prompt,
            &[],
            None,
            &[],
            false,
            "",
            canvas,
            &format!("character \"{}\"", entity.id),
        )
        .await?;
        front.save(&front_path).ok()?;
        urls = match std::fs::read(&front_path) {
            Ok(bytes) => vec![openrouter::data_url_from_image(&bytes)],
            Err(_) => return None,
        };
    }

    // A second 3/4 view gives the model a fuller sense of identity, which holds far better across
    // varied poses/angles than a single frontal portrait. Non-fatal: skip it if it fails.
    if reuse_existing {
        if let Ok(bytes) = std::fs::read(&side_path) {
            urls.push(openrouter::data_url_from_image(&bytes));
            return Some(urls);
        }
    }
    let prompt_b = format!(
        "A three-quarter angle reference photograph of the SAME person, same identity and outfit: \
         {}. Plain neutral background, sharp focus, head and torso visible.",
        entity.description
    );
    if let Some(side) = generate_one(
        or,
        &prompt_b,
        &[],
        None,
        &[Reference {
            label: "Front portrait of the same subject".into(),
            data_url: urls[0].clone(),
        }],
        false,
        "",
        canvas,
        &format!("character \"{}\" (3/4 view)", entity.id),
    )
    .await
    {
        if side.save(&side_path).is_ok() {
            if let Ok(b) = std::fs::read(&side_path) {
                urls.push(openrouter::data_url_from_image(&b));
            }
        }
    }
    Some(urls)
}

/// Produce a recurring location's establishing reference (no people) as a data URL, generated from
/// its canonical description. Saved as `location-<id>.jpg`.
async fn build_location_ref(
    or: &OpenRouter,
    entity: &Entity,
    canvas: Canvas,
    dir: &Path,
    reuse_existing: bool,
) -> Option<String> {
    let path = dir.join(format!("location-{}.jpg", slug(&entity.id)));
    if reuse_existing {
        if let Ok(bytes) = std::fs::read(&path) {
            return Some(openrouter::data_url_from_image(&bytes));
        }
    }
    println!(
        "  building location reference \"{}\": {}",
        entity.id, entity.description
    );
    let prompt = build_location_ref_prompt(entity, canvas);
    let img = generate_one(
        or,
        &prompt,
        &[],
        None,
        &[],
        false,
        "",
        canvas,
        &format!("location \"{}\"", entity.id),
    )
    .await?;
    img.save(&path).ok()?;
    std::fs::read(&path)
        .ok()
        .map(|b| openrouter::data_url_from_image(&b))
}

/// Describe the requested image orientation from its output canvas.
fn aspect_phrase(canvas: Canvas) -> &'static str {
    if canvas.w > canvas.h {
        "landscape 16:9"
    } else {
        "vertical 9:16"
    }
}

/// Assemble a location's establishing reference prompt without I/O for focused testing.
fn build_location_ref_prompt(entity: &Entity, canvas: Canvas) -> String {
    format!(
        "A clear establishing photograph of this location with NO people in frame, with the \
         location's main repeated furniture/setting (e.g. a representative two-person table) shown \
         clearly in the foreground. Render every repeated element identically and EXACTLY as \
         described — same surfaces, same settings, same props — so the image is an internally \
         consistent, unambiguous reference: {}. {}, sharp focus, cinematic lighting.",
        entity.description,
        aspect_phrase(canvas)
    )
}

/// Assemble the text prompt for one image generation. Pure (no I/O) so the branch logic is
/// unit-testable. `people`/`location` are the recurring entities in this scene (for the canonical
/// text lock); `references` are the attached anchor images, listed in attachment order.
/// `narration_line` is the spoken beat this frame accompanies (empty for references/posters).
/// `canvas` sets the aspect the prompt asks for (vertical 9:16 reel / landscape 16:9 youtube).
fn build_image_prompt(
    image_prompt: &str,
    people: &[&Entity],
    location: Option<&Entity>,
    references: &[Reference],
    style: bool,
    narration_line: &str,
    canvas: Canvas,
) -> String {
    let aspect = aspect_phrase(canvas);
    // An explicit instruction makes image-output models far less likely to reply with text, and
    // the screen/UI clause heads off the two classic device failure modes: garbled on-screen
    // interfaces and a display painted onto the wrong face of a monitor.
    let mut prompt = format!(
        "Generate one photorealistic {aspect} photograph. Do not include any text, words, \
         captions, or watermarks in the image, and do not render any user interface, software \
         window, form, dashboard, web page, app, chart, or readable text on any screen — those \
         come out as garbled gibberish. Any device screen (monitor, laptop, phone, TV) shows \
         only a soft, indistinct glow or an out-of-focus blur, and a display appears ONLY on the \
         device's FRONT face — never on its back, sides, or edges (the rear of a monitor is a \
         solid, opaque casing with no picture). Render a SINGLE, unified, full-frame photograph — \
         never a split-screen, diptych, side-by-side, before/after, collage, grid, triptych, or \
         multi-panel composition. Every person must be fully and solidly rendered: no \
         translucent, ghosted, faded, doubled, or partially-formed figures, and no posters, \
         mirrors, or reflections that read as extra people."
    );

    if !references.is_empty() {
        // Each reference image is attached inline immediately after its own label, so the model
        // already knows which image is which. Restate the locks and forbid the classic failure
        // modes (cloning the anchor as a second subject, merging/duplicating people, applying a
        // recurring identity to a one-off stranger).
        prompt.push_str(
            " Each attached image is preceded by a label naming what it anchors. \
             Match each attached reference EXACTLY — for every PERSON keep the same face, hair, \
             build, age, and complete outfit (including sleeve length); for the LOCATION keep the \
             same decor, materials, colour palette, and lighting. Depict each listed person exactly \
             once: never duplicate or merge them (no twins, no extra or merged heads, limbs, or \
             tails), and do not copy a reference in as an additional subject. Anyone NOT in the \
             reference list is a DIFFERENT individual — give them a clearly distinct face, hair, \
             build, and clothing, and do not apply a reference identity to them.",
        );
    }

    // Canonical text lock — pins the fixed traits even when a reference image is missing.
    let described: Vec<&&Entity> = people
        .iter()
        .filter(|p| !p.description.trim().is_empty())
        .collect();
    if !described.is_empty() {
        prompt.push_str(" Recurring people in this scene, keep EXACTLY consistent: ");
        for p in described {
            prompt.push_str(&format!("[{}] {}; ", p.id, p.description));
        }
    }
    if let Some(loc) = location {
        if !loc.description.trim().is_empty() {
            prompt.push_str(&format!(
                " Setting, keep EXACTLY consistent: {}.",
                loc.description
            ));
        }
    }

    if style {
        prompt.push_str(HOUSE_STYLE);
    }

    // The spoken beat this frame accompanies, so the visual matches the story moment rather
    // than drifting to a generic rendering of the image prompt alone.
    if !narration_line.trim().is_empty() {
        prompt.push_str(&format!(
            " This frame illustrates the spoken narration: \"{}\" — match its moment and \
             emotion, but do NOT render these words as text.",
            narration_line.trim()
        ));
    }

    prompt.push_str(&format!(" Scene: {image_prompt}"));
    prompt
}

/// Try to generate and crop one image, retrying on soft refusals / decode errors. `people`,
/// `location`, and `references` steer the model toward consistent recurring entities;
/// `narration_line` ties the frame to its spoken beat (pass `""` for references/posters).
// Reference generation, posters, and scenes share this one entry point; the argument count
// mirrors `build_image_prompt` rather than warranting an options struct.
#[allow(clippy::too_many_arguments)]
async fn generate_one(
    or: &OpenRouter,
    image_prompt: &str,
    people: &[&Entity],
    location: Option<&Entity>,
    references: &[Reference],
    style: bool,
    narration_line: &str,
    canvas: Canvas,
    label: &str,
) -> Option<RgbImage> {
    let prompt = build_image_prompt(
        image_prompt,
        people,
        location,
        references,
        style,
        narration_line,
        canvas,
    );
    // Pass each reference as (label, data_url) so the model receives the label inline before its image.
    let labeled: Vec<(String, String)> = references
        .iter()
        .map(|r| (format!("Reference image — {}", r.label), r.data_url.clone()))
        .collect();

    // Only reference sheets are reusable. A fresh scene candidate must remain independent.
    let cache = or.reference_cache.as_ref().filter(|_| !style).map(|dir| {
        use sha2::{Digest, Sha256};
        let key = serde_json::to_vec(&(&or.image_model, &or.aspect, &prompt, &labeled)).unwrap();
        use base64::Engine;
        let digest = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(key));
        dir.join(format!("{digest}.image"))
    });
    if let Some(hit) = cache
        .as_ref()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|bytes| crop_to_aspect(&bytes, canvas).ok())
    {
        return Some(hit);
    }
    for attempt in 1..=MAX_ATTEMPTS {
        match or.generate_image(&prompt, &labeled).await {
            Ok(bytes) => match crop_to_aspect(&bytes, canvas) {
                Ok(img) => {
                    if let Some(path) = &cache {
                        let tmp = path.with_extension(format!("{}.part", std::process::id()));
                        if let Err(err) =
                            std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(tmp, path))
                        {
                            eprintln!("  reference cache write failed: {err}");
                        }
                    }
                    return Some(img);
                }
                Err(e) => {
                    eprintln!("  {label}: decode/crop failed (try {attempt}/{MAX_ATTEMPTS}): {e}")
                }
            },
            Err(e) => eprintln!("  {label}: {e} (try {attempt}/{MAX_ATTEMPTS})"),
        }
    }
    None
}

/// Map each recurring location id to its "anchor" scene — the first (lowest-index) scene set there.
/// The anchor renders first; the location's other scenes are chained onto its actual image so fine
/// props propagate. Scenes with no `location_id` are excluded (they have no chain dependency).
fn location_anchors(scenes: &[Scene]) -> HashMap<String, usize> {
    let mut anchor_of: HashMap<String, usize> = HashMap::new();
    for (i, scene) in scenes.iter().enumerate() {
        let lid = scene.location_id.trim();
        if !lid.is_empty() {
            anchor_of.entry(lid.to_string()).or_insert(i);
        }
    }
    anchor_of
}

/// Sanitize a model-generated entity id into a filesystem-safe filename stem. `pub(crate)` so
/// video mode can find the `character-<id>.jpg` portraits this module saved.
pub(crate) fn slug(id: &str) -> String {
    let s: String = id
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "x".to_string()
    } else {
        s
    }
}

/// Center-crop to the canvas's aspect ratio then resize to the canvas. The safety net behind
/// the aspect the API was asked for — a no-op crop when the model already returned that ratio.
fn crop_to_aspect(bytes: &[u8], canvas: Canvas) -> Result<RgbImage> {
    let img = image::load_from_memory(bytes)?.to_rgb8();
    let (w, h) = img.dimensions();
    let target = canvas.w as f64 / canvas.h as f64;
    let current = w as f64 / h as f64;

    let (cw, ch) = if current > target {
        ((h as f64 * target).round() as u32, h) // too wide -> trim sides
    } else {
        (w, (w as f64 / target).round() as u32) // too tall -> trim top/bottom
    };
    let x = (w - cw) / 2;
    let y = (h - ch) / 2;
    let cropped = imageops::crop_imm(&img, x, y, cw, ch).to_image();
    Ok(imageops::resize(
        &cropped,
        canvas.w,
        canvas.h,
        imageops::FilterType::Lanczos3,
    ))
}

/// A simple slate so a failed scene still renders something on-screen.
fn placeholder(idx: usize, canvas: Canvas) -> RgbImage {
    let shades = [
        Rgb([30, 30, 40]),
        Rgb([40, 30, 45]),
        Rgb([30, 40, 45]),
        Rgb([45, 40, 30]),
    ];
    RgbImage::from_pixel(canvas.w, canvas.h, shades[idx % shades.len()])
}

#[cfg(test)]
mod tests {
    use super::{
        attempt_budget, build_image_prompt, build_location_ref_prompt, judge_instruction,
        location_anchors, missing_scenes, slug, Reference, MAX_VALIDATE_ATTEMPTS,
    };
    use crate::config::Canvas;
    use crate::model::{Entity, Scene};

    const REEL: Canvas = Canvas { w: 1080, h: 1920 };
    const YT: Canvas = Canvas { w: 1920, h: 1080 };

    #[test]
    fn validation_attempt_budget_never_exceeds_requested_candidates() {
        assert_eq!(attempt_budget(0), 1);
        assert_eq!(attempt_budget(2), 2);
        assert_eq!(attempt_budget(3), 3);
        assert_eq!(attempt_budget(MAX_VALIDATE_ATTEMPTS), MAX_VALIDATE_ATTEMPTS);
        assert_eq!(
            attempt_budget(MAX_VALIDATE_ATTEMPTS + 1),
            MAX_VALIDATE_ATTEMPTS
        );
    }

    fn ent(id: &str, desc: &str) -> Entity {
        Entity {
            id: id.to_string(),
            description: desc.to_string(),
        }
    }

    #[test]
    fn prompt_lists_references_in_order_and_locks_each() {
        let man = ent("man", "a man ~28, dark wavy hair");
        let date = ent("date", "a woman ~27, black hair in a low bun");
        let people = vec![&man, &date];
        let refs = vec![
            Reference {
                label: "PERSON \"man\" (a man ~28)".to_string(),
                data_url: "x".to_string(),
            },
            Reference {
                label: "PERSON \"date\" (a woman ~27)".to_string(),
                data_url: "y".to_string(),
            },
        ];
        let p = build_image_prompt(
            "they laugh at a table",
            &people,
            None,
            &refs,
            false,
            "",
            REEL,
        );
        // References are labeled inline (in the API payload), so the prompt restates the locks
        // rather than enumerating images by number.
        assert!(p.contains("Each attached image is preceded by a label"));
        assert!(p.contains("Match each attached reference EXACTLY"));
        assert!(p.contains("DIFFERENT individual"));
        // Canonical text lock repeats the fixed traits — exactly ONCE (a duplicated lock block
        // shipped once as a copy-paste bug; this pins the fix).
        assert_eq!(p.matches("keep EXACTLY consistent").count(), 1);
        assert!(p.contains("black hair in a low bun"));
        assert!(p.contains("Scene: they laugh at a table"));
        // style=false → no house-style suffix.
        assert!(!p.contains("Photographic style"));
    }

    #[test]
    fn house_style_only_when_enabled() {
        assert!(
            build_image_prompt("a street", &[], None, &[], true, "", REEL)
                .contains("Photographic style")
        );
        assert!(
            !build_image_prompt("a street", &[], None, &[], false, "", REEL)
                .contains("Photographic style")
        );
    }

    #[test]
    fn prompt_injects_location_text_lock() {
        let loc = ent("bistro", "exposed brick, brass lights, amber palette");
        let p = build_image_prompt("a candlelit table", &[], Some(&loc), &[], false, "", REEL);
        assert!(p.contains(
            "Setting, keep EXACTLY consistent: exposed brick, brass lights, amber palette"
        ));
        // The setting lock appears exactly once (pins the duplicated-lock fix).
        assert_eq!(p.matches("Setting, keep EXACTLY consistent").count(), 1);
        // No references attached -> no reference lock block.
        assert!(!p.contains("Match each attached reference"));
    }

    #[test]
    fn prompt_without_entities_is_independent() {
        // No recurring people/location and no references: a plain, independent generation.
        let p = build_image_prompt("a bustling crowd", &[], None, &[], false, "", REEL);
        assert!(!p.contains("Match each attached reference"));
        assert!(!p.contains("keep EXACTLY consistent"));
        assert!(p.contains("Scene: a bustling crowd"));
    }

    #[test]
    fn prompt_ties_frame_to_narration_line() {
        // The spoken beat is quoted so the visual matches the story moment...
        let p = build_image_prompt(
            "a snowy path",
            &[],
            None,
            &[],
            true,
            "He found a mitten.",
            REEL,
        );
        assert!(p.contains("spoken narration: \"He found a mitten.\""));
        assert!(p.contains("do NOT render these words as text"));
        // ...but reference portraits / posters pass "" and get no narration block.
        let p = build_image_prompt("a portrait", &[], None, &[], false, "  ", REEL);
        assert!(!p.contains("spoken narration"));
    }

    #[test]
    fn prompt_aspect_tracks_canvas_and_bans_screen_ui() {
        // Aspect word follows the canvas orientation, not a hardcoded "vertical".
        let reel = build_image_prompt("an office", &[], None, &[], false, "", REEL);
        assert!(reel.contains("photorealistic vertical 9:16 photograph"));
        let yt = build_image_prompt("an office", &[], None, &[], false, "", YT);
        assert!(yt.contains("photorealistic landscape 16:9 photograph"));
        // The screen/UI guard is present in both: no rendered UI, and a display only on the
        // device's front face (kills the "screen on the back of the monitor" artifact).
        for p in [&reel, &yt] {
            assert!(p.contains("do not render any user interface"));
            assert!(p.contains("device's FRONT face"));
        }
    }

    #[test]
    fn location_reference_aspect_tracks_canvas() {
        let location = ent("bistro", "exposed brick, brass lights, amber palette");
        assert!(build_location_ref_prompt(&location, REEL).contains("vertical 9:16"));
        assert!(build_location_ref_prompt(&location, YT).contains("landscape 16:9"));
    }

    #[test]
    fn judge_rubric_reduces_without_references() {
        let man = ent("man", "a man ~28, dark wavy hair");
        let people = vec![&man];
        // With references: the full continuity rubric.
        let full = judge_instruction(&people, None, true);
        assert!(full.contains("references it must match"));
        assert!(full.contains("SAME seating"));
        // Without references: only composition + anatomy/structure checks remain.
        let reduced = judge_instruction(&people, None, false);
        assert!(reduced.contains("no references to compare against"));
        assert!(reduced.contains("anatomically AND structurally sound"));
        assert!(!reduced.contains("seating"));
        assert!(!reduced.contains("must match their reference"));
        // BOTH rubrics carry the device-screen check (the reference-less reduced rubric is the
        // one that applies to abstract-topic scenes like the office/monitor shot).
        for i in [&full, &reduced] {
            assert!(i.contains("rear casing"));
            assert!(i.contains("garbled gibberish"));
        }
        // Both end with the verdict contract.
        for i in [&full, &reduced] {
            assert!(i.contains("Set consistent=true only if ALL checks pass"));
        }
    }

    #[test]
    fn location_anchor_is_first_scene_per_location() {
        let sc = |loc: &str| Scene {
            id: String::new(),
            line: String::new(),
            image_prompt: String::new(),
            cast_ids: Vec::new(),
            location_id: loc.to_string(),
            transition: String::new(),
            motion_prompt: String::new(),
        };
        // scenes: [none, none, bistro, bistro, bistro] → bistro's anchor is index 2.
        let scenes = vec![sc(""), sc(""), sc("bistro"), sc("bistro"), sc("bistro")];
        let anchors = location_anchors(&scenes);
        assert_eq!(anchors.get("bistro"), Some(&2));
        assert_eq!(anchors.len(), 1); // location-less scenes don't create anchors
    }

    #[test]
    fn slug_is_filesystem_safe() {
        assert_eq!(slug("man"), "man");
        assert_eq!(slug("the date"), "the-date");
        assert_eq!(slug("  weird/id!  "), "weird-id");
        assert_eq!(slug("///"), "x");
    }

    #[test]
    fn missing_scenes_skips_existing_stills() {
        let dir = std::env::temp_dir().join(format!(
            "reelmaestro-images-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock precedes Unix epoch")
                .as_nanos()
        ));
        std::fs::create_dir(&dir).expect("create temporary test directory");
        std::fs::write(dir.join("scene-00.jpg"), []).expect("create existing scene 0");
        std::fs::write(dir.join("scene-02.jpg"), []).expect("create existing scene 2");

        assert_eq!(missing_scenes(&dir, 4), vec![1, 3]);
        std::fs::remove_dir_all(dir).expect("remove temporary test directory");
    }
}
