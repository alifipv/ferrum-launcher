//! Offline player skin: keeps a custom 64x64 skin PNG, converts it between
//! the wide ("Steve") and slim ("Alex") arm layouts, and applies it on offline
//! launches through a generated resource pack that replaces Minecraft's
//! default player textures.
//!
//! Why a resource pack: an offline account has no Mojang session, so the game
//! never receives skin textures and falls back to one of its 18 built-in
//! default skins. Which of those is used depends only on the UUID
//! (`DefaultPlayerSkin.get(uuid)` = `DEFAULT_SKINS[floorMod(uuid.hashCode(), 18)]`,
//! indices 0-8 slim, 9-17 wide). Overriding those textures in a resource pack
//! therefore replaces the look of every offline player without mods; the skin
//! has to be converted if its arm layout differs from the model the UUID picks.

use anyhow::{anyhow, bail, Context, Result};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ImageEncoder, RgbaImage};
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

/// Resource pack file name inside `<game_dir>/resourcepacks/`.
pub const PACK_FILE: &str = "ferrum-offline-skin.zip";
/// Entry as it appears in `options.txt` → `resourcePacks`.
pub const PACK_REF: &str = "file/ferrum-offline-skin.zip";

/// Names of Minecraft's built-in default skins (1.19.3+ layout).
const DEFAULT_SKIN_NAMES: [&str; 9] = [
    "alex", "ari", "efe", "kai", "makena", "noor", "steve", "sunny", "zuri",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkinModel {
    Wide,
    Slim,
}

impl SkinModel {
    pub fn as_str(self) -> &'static str {
        match self {
            SkinModel::Wide => "wide",
            SkinModel::Slim => "slim",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SkinModel::Wide => "Wide",
            SkinModel::Slim => "Slim",
        }
    }

    pub fn parse(s: &str) -> SkinModel {
        if s.trim().eq_ignore_ascii_case("slim") {
            SkinModel::Slim
        } else {
            SkinModel::Wide
        }
    }
}

/// Where Ferrum keeps its managed copy of the offline skin.
pub fn managed_skin_path() -> PathBuf {
    crate::config::config_dir().join("skins").join("offline.png")
}

// ---------------------------------------------------------------------------
// PNG loading / saving
// ---------------------------------------------------------------------------

/// Decodes a skin PNG and brings legacy 64x32 skins into the modern 64x64 layout.
pub fn decode_skin(bytes: &[u8]) -> Result<RgbaImage> {
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map_err(|e| anyhow!("not a readable PNG image ({e})"))?
        .to_rgba8();
    match (img.width(), img.height()) {
        (64, 64) => Ok(img),
        (64, 32) => Ok(upgrade_legacy_skin(&img)),
        (w, h) => bail!("skin must be 64x64 pixels (or a legacy 64x32 skin), got {w}x{h}"),
    }
}

/// Old 64x32 skins have a single leg texture at (0,16); the modern layout
/// keeps the right leg there and expects a copy at (16,48) for the left leg.
fn upgrade_legacy_skin(old: &RgbaImage) -> RgbaImage {
    let mut out = RgbaImage::new(64, 64);
    for y in 0..32 {
        for x in 0..64 {
            out.put_pixel(x, y, *old.get_pixel(x, y));
        }
    }
    for y in 16..32 {
        for x in 0..16 {
            out.put_pixel(x + 16, y + 32, *old.get_pixel(x, y));
        }
    }
    out
}

/// Encodes an RGBA skin as PNG bytes.
pub fn encode_skin(img: &RgbaImage) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
        )
        .context("encoding skin PNG")?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Which default model does an offline UUID get?
// ---------------------------------------------------------------------------

/// Reproduces `DefaultPlayerSkin.get(uuid)` for the modern (1.19.3+) default
/// skin list: `DEFAULT_SKINS[Math.floorMod(uuid.hashCode(), 18)]`, where the
/// first nine entries use the slim model and the last nine the wide model.
pub fn default_model_for_uuid(uuid_hex: &str) -> SkinModel {
    let clean: String = uuid_hex.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() != 32 {
        return SkinModel::Wide;
    }
    let (Ok(hi), Ok(lo)) = (
        u64::from_str_radix(&clean[..16], 16),
        u64::from_str_radix(&clean[16..], 16),
    ) else {
        return SkinModel::Wide;
    };
    // Java: long hilo = mostSigBits ^ leastSigBits; return (int)(hilo >> 32) ^ (int)hilo;
    let hilo = (hi ^ lo) as i64;
    let hash = ((hilo >> 32) as i32) ^ (hilo as i32);
    if hash.rem_euclid(18) < 9 {
        SkinModel::Slim
    } else {
        SkinModel::Wide
    }
}

// ---------------------------------------------------------------------------
// Wide <-> slim conversion
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Face {
    /// Offset from the arm's base UV corner.
    du: u32,
    dv: u32,
    w: u32,
    h: u32,
}

/// Texture layout of the 6 faces of one arm; order: top, bottom, right side,
/// front, left side, back. Coordinates are relative to the arm's base corner.
const WIDE_FACES: [Face; 6] = [
    Face { du: 4, dv: 0, w: 4, h: 4 },
    Face { du: 8, dv: 0, w: 4, h: 4 },
    Face { du: 0, dv: 4, w: 4, h: 12 },
    Face { du: 4, dv: 4, w: 4, h: 12 },
    Face { du: 8, dv: 4, w: 4, h: 12 },
    Face { du: 12, dv: 4, w: 4, h: 12 },
];
const SLIM_FACES: [Face; 6] = [
    Face { du: 4, dv: 0, w: 3, h: 4 },
    Face { du: 7, dv: 0, w: 3, h: 4 },
    Face { du: 0, dv: 4, w: 4, h: 12 },
    Face { du: 4, dv: 4, w: 3, h: 12 },
    Face { du: 7, dv: 4, w: 4, h: 12 },
    Face { du: 11, dv: 4, w: 3, h: 12 },
];

/// Base UV corners of the four 16x16 arm texture blocks: right arm, right
/// arm overlay, left arm, left arm overlay.
const ARM_BASES: [(u32, u32); 4] = [(40, 16), (40, 32), (32, 48), (48, 48)];

fn in_arm_block(x: u32, y: u32) -> bool {
    ARM_BASES
        .iter()
        .any(|&(u, v)| x >= u && x < u + 16 && y >= v && y < v + 16)
}

/// Converts a 64x64 skin between the wide and slim arm layouts.
///
/// Wide → slim drops the last pixel column of the front/back/top/bottom arm
/// faces (the arm gets one pixel thinner, the 4px-deep side faces stay).
/// Slim → wide duplicates that column again. Side faces are copied unchanged.
pub fn convert_skin(src: &RgbaImage, from: SkinModel, to: SkinModel) -> RgbaImage {
    if from == to {
        return src.clone();
    }
    let src_faces: &[Face; 6] = if from == SkinModel::Wide { &WIDE_FACES } else { &SLIM_FACES };
    let dst_faces: &[Face; 6] = if to == SkinModel::Wide { &WIDE_FACES } else { &SLIM_FACES };

    let mut out = RgbaImage::new(64, 64);
    // Everything outside the arm blocks is identical in both layouts.
    for y in 0..64 {
        for x in 0..64 {
            if !in_arm_block(x, y) {
                out.put_pixel(x, y, *src.get_pixel(x, y));
            }
        }
    }
    for &(u, v) in &ARM_BASES {
        for i in 0..6 {
            let sf = src_faces[i];
            let df = dst_faces[i];
            for dy in 0..df.h {
                for dx in 0..df.w {
                    // Copy the first min(src, dst) columns; when widening, the
                    // last source column is repeated to fill the extra column.
                    let scx = dx.min(sf.w - 1);
                    let pixel = *src.get_pixel(u + sf.du + scx, v + sf.dv + dy);
                    out.put_pixel(u + df.du + dx, v + df.dv + dy, pixel);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Resource pack
// ---------------------------------------------------------------------------

/// Reads the resource pack format from `version.json` inside the client jar
/// (`pack_version.resource_major`). Older versions without that field return
/// `None` and the pack falls back to a permissive range.
pub fn pack_format_from_jar(client_jar: &Path) -> Option<u32> {
    let file = std::fs::File::open(client_jar).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut entry = archive.by_name("version.json").ok()?;
    let mut raw = String::new();
    entry.read_to_string(&mut raw).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value
        .get("pack_version")?
        .get("resource_major")?
        .as_u64()
        .map(|n| n as u32)
}

/// `lastPreMinorVersion` for resource packs in Minecraft 1.21.9+/26.x: the
/// last old-style numeric format before `min_format`/`max_format` became
/// mandatory. Versions newer than this reject packs that declare a format
/// above it without the new fields.
const LAST_PRE_MINOR_RESOURCE_FORMAT: u32 = 64;
/// Oldest format covered by the multi-version declaration (1.20).
const MULTI_VERSION_MIN_FORMAT: u32 = 15;

/// Builds the resource pack zip: overrides every built-in default skin texture
/// (modern `wide/` + `slim/` sets as well as the pre-1.19.3 `steve`/`alex`).
///
/// `pack.mcmeta` carries both the legacy `pack_format`/`supported_formats`
/// fields (needed by older game versions) and the `min_format`/`max_format`
/// fields that Minecraft 1.21.9+ (format > 64) requires; the game validates
/// that both descriptions agree on the supported range.
pub fn build_pack(skin_png: &[u8], pack_format: Option<u32>) -> Result<Vec<u8>> {
    let f = pack_format.unwrap_or(MULTI_VERSION_MIN_FORMAT);
    let meta = if f >= MULTI_VERSION_MIN_FORMAT {
        let min = MULTI_VERSION_MIN_FORMAT.min(f);
        let max = f;
        if f > LAST_PRE_MINOR_RESOURCE_FORMAT {
            serde_json::json!({
                "pack": {
                    "description": "Ferrum offline player skin",
                    "pack_format": f,
                    "supported_formats": { "min_inclusive": min, "max_inclusive": max },
                    "min_format": min,
                    "max_format": max
                }
            })
        } else {
            // Old-style-only is enough for pre-1.21.9 games and stays valid
            // for the transitional versions that understand both schemas.
            serde_json::json!({
                "pack": {
                    "description": "Ferrum offline player skin",
                    "pack_format": f,
                    "supported_formats": { "min_inclusive": min, "max_inclusive": max }
                }
            })
        }
    } else {
        serde_json::json!({
            "pack": {
                "description": "Ferrum offline player skin",
                "pack_format": f,
                "supported_formats": { "min_inclusive": f, "max_inclusive": f }
            }
        })
    };
    let opts = || {
        zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
    };
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    writer.start_file("pack.mcmeta", opts())?;
    writer.write_all(serde_json::to_string(&meta)?.as_bytes())?;

    for name in DEFAULT_SKIN_NAMES {
        for model in ["wide", "slim"] {
            let path = format!("assets/minecraft/textures/entity/player/{model}/{name}.png");
            writer.start_file(path, opts())?;
            writer.write_all(skin_png)?;
        }
    }
    for legacy in ["steve", "alex"] {
        let path = format!("assets/minecraft/textures/entity/{legacy}.png");
        writer.start_file(path, opts())?;
        writer.write_all(skin_png)?;
    }
    let cursor = writer.finish()?;
    Ok(cursor.into_inner())
}

// ---------------------------------------------------------------------------
// options.txt handling
// ---------------------------------------------------------------------------

/// Adds (`enable`) or removes the Ferrum skin pack in `<game_dir>/options.txt`
/// → `resourcePacks`. Returns without touching the file when nothing changes.
fn update_options(game_dir: &Path, enable: bool) -> Result<()> {
    let path = game_dir.join("options.txt");
    let existing = match std::fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if existing.is_none() && !enable {
        return Ok(());
    }
    let mut lines: Vec<String> = existing
        .as_deref()
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default();
    let mut found = false;
    let mut changed = false;
    for line in lines.iter_mut() {
        if let Some(rest) = line.strip_prefix("resourcePacks:") {
            found = true;
            let mut packs: Vec<String> = serde_json::from_str(rest.trim()).unwrap_or_default();
            let before = packs.clone();
            if enable {
                if !packs.iter().any(|p| p == PACK_REF) {
                    packs.push(PACK_REF.to_string());
                }
            } else {
                packs.retain(|p| p != PACK_REF);
            }
            if packs != before {
                *line = format!("resourcePacks:{}", serde_json::to_string(&packs)?);
                changed = true;
            }
            break;
        }
    }
    if enable && !found {
        lines.push(format!(
            "resourcePacks:{}",
            serde_json::to_string(&vec![PACK_REF.to_string()])?
        ));
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    let mut out = lines.join("\n");
    if out.is_empty() || existing.as_deref().map_or(true, |s| s.ends_with('\n')) {
        out.push('\n');
    }
    let tmp = game_dir.join("options.txt.ferrum-tmp");
    std::fs::write(&tmp, out).with_context(|| format!("writing {}", tmp.display()))?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub path: PathBuf,
    pub model: SkinModel,
    pub requested: SkinModel,
    pub converted: bool,
}

impl ApplyReport {
    pub fn describe(&self) -> String {
        if self.converted {
            format!(
                "offline skin applied using the {} model (converted from {}) via {}",
                self.model.label(),
                self.requested.label(),
                self.path.display()
            )
        } else {
            format!(
                "offline skin applied using the {} model via {}",
                self.model.label(),
                self.path.display()
            )
        }
    }
}

/// Generates/refreshes the resource pack for an offline launch.
///
/// `offline_uuid` is `Some` only for offline accounts; `skin_png` is the raw
/// skin file. When either is missing, any previously generated pack and its
/// `options.txt` entry are removed instead (the game goes back to its normal
/// defaults). Returns the report when a pack is active.
pub fn apply_for_launch(
    game_dir: &Path,
    version_id: &str,
    offline_uuid: Option<&str>,
    skin_png: Option<&[u8]>,
    requested: SkinModel,
) -> Result<Option<ApplyReport>> {
    let (Some(uuid), Some(png)) = (offline_uuid, skin_png) else {
        remove_pack(game_dir)?;
        return Ok(None);
    };
    let image = decode_skin(png)?;
    let default_model = default_model_for_uuid(uuid);
    let converted = default_model != requested;
    let final_image = if converted {
        convert_skin(&image, requested, default_model)
    } else {
        image
    };
    let final_png = encode_skin(&final_image)?;

    let client_jar = crate::version::resolve(game_dir, version_id)
        .ok()
        .and_then(|r| r.client_jar);
    let pack_format = client_jar.as_deref().and_then(pack_format_from_jar);
    let pack = build_pack(&final_png, pack_format)?;

    let dir = game_dir.join("resourcepacks");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(PACK_FILE);
    let tmp = dir.join(format!("{PACK_FILE}.tmp"));
    std::fs::write(&tmp, &pack).with_context(|| format!("writing {}", tmp.display()))?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&path);
        std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    }
    update_options(game_dir, true)?;
    Ok(Some(ApplyReport {
        path,
        model: default_model,
        requested,
        converted,
    }))
}

/// Removes Ferrum's skin pack file (if any) and its `options.txt` entry.
pub fn remove_pack(game_dir: &Path) -> Result<()> {
    let path = game_dir.join("resourcepacks").join(PACK_FILE);
    if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    update_options(game_dir, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn solid_wide() -> RgbaImage {
        let mut img = RgbaImage::new(64, 64);
        // Distinct colour per arm face so the remapping can be verified.
        let colours = [
            Rgba([1, 0, 0, 255]),
            Rgba([2, 0, 0, 255]),
            Rgba([3, 0, 0, 255]),
            Rgba([4, 0, 0, 255]),
            Rgba([5, 0, 0, 255]),
            Rgba([6, 0, 0, 255]),
        ];
        for &(u, v) in &ARM_BASES {
            for (i, f) in WIDE_FACES.iter().enumerate() {
                for dy in 0..f.h {
                    for dx in 0..f.w {
                        img.put_pixel(u + f.du + dx, v + f.dv + dy, colours[i]);
                    }
                }
            }
        }
        // marker pixel on the body (outside arm blocks)
        img.put_pixel(20, 20, Rgba([9, 9, 9, 255]));
        img
    }

    fn png_roundtrip(img: &RgbaImage) -> RgbaImage {
        let bytes = encode_skin(img).unwrap();
        decode_skin(&bytes).unwrap()
    }

    #[test]
    fn decode_rejects_wrong_dimensions_and_non_png() {
        let small = RgbaImage::new(32, 32);
        assert!(decode_skin(&encode_skin(&small).unwrap()).is_err());
        assert!(decode_skin(b"not a png").is_err());
    }

    #[test]
    fn legacy_64x32_skins_are_upgraded() {
        let mut old = RgbaImage::new(64, 32);
        old.put_pixel(3, 20, Rgba([7, 8, 9, 255]));
        old.put_pixel(4, 20, Rgba([7, 8, 9, 255]));
        // Encode the 64x32 image directly (encode_skin works on any size).
        let bytes = encode_skin(&old).unwrap();
        let upgraded = decode_skin(&bytes).unwrap();
        assert_eq!(upgraded.dimensions(), (64, 64));
        assert_eq!(*upgraded.get_pixel(3, 20), Rgba([7, 8, 9, 255]));
        // Left leg block at (16,48) is a copy of the old leg block at (0,16).
        assert_eq!(*upgraded.get_pixel(19, 52), Rgba([7, 8, 9, 255]));
        assert_eq!(*upgraded.get_pixel(20, 52), Rgba([7, 8, 9, 255]));
    }

    #[test]
    fn wide_to_slim_drops_one_column_and_keeps_side_faces() {
        let wide = solid_wide();
        let slim = convert_skin(&wide, SkinModel::Wide, SkinModel::Slim);
        // Body pixel untouched.
        assert_eq!(*slim.get_pixel(20, 20), Rgba([9, 9, 9, 255]));
        // Right arm front face: slim at (44,20) 3x12; wide at (44,20) 4x12.
        for dy in 0..12 {
            for dx in 0..3 {
                assert_eq!(*slim.get_pixel(44 + dx, 20 + dy), Rgba([4, 0, 0, 255]));
            }
        }
        // The 4th wide column (on the old front face) is now the start of the
        // slim left side face, which holds the side colour.
        assert_eq!(*slim.get_pixel(47, 20), Rgba([5, 0, 0, 255]));
        assert_eq!(*slim.get_pixel(50, 20), Rgba([5, 0, 0, 255]));
        // Slim back face at (51,20) 3x12 uses the back colour.
        assert_eq!(*slim.get_pixel(51, 20), Rgba([6, 0, 0, 255]));
        assert_eq!(*slim.get_pixel(53, 20), Rgba([6, 0, 0, 255]));
        // Top face is 3x4 at (44,16); bottom 3x4 at (47,16).
        assert_eq!(*slim.get_pixel(44, 16), Rgba([1, 0, 0, 255]));
        assert_eq!(*slim.get_pixel(46, 19), Rgba([1, 0, 0, 255]));
        assert_eq!(*slim.get_pixel(47, 16), Rgba([2, 0, 0, 255]));
        assert_eq!(*slim.get_pixel(49, 19), Rgba([2, 0, 0, 255]));
    }

    #[test]
    fn slim_to_wide_adds_a_column_and_roundtrips_consistent_faces() {
        let wide = solid_wide();
        let slim = convert_skin(&wide, SkinModel::Wide, SkinModel::Slim);
        let back = convert_skin(&slim, SkinModel::Slim, SkinModel::Wide);
        // Every face is filled with its own colour again, 4 columns wide.
        for &(u, v) in &ARM_BASES {
            let colours = [
                Rgba([1, 0, 0, 255]),
                Rgba([2, 0, 0, 255]),
                Rgba([3, 0, 0, 255]),
                Rgba([4, 0, 0, 255]),
                Rgba([5, 0, 0, 255]),
                Rgba([6, 0, 0, 255]),
            ];
            for (i, f) in WIDE_FACES.iter().enumerate() {
                for dy in 0..f.h {
                    for dx in 0..f.w {
                        assert_eq!(
                            *back.get_pixel(u + f.du + dx, v + f.dv + dy),
                            colours[i],
                            "face {i} at ({}, {})",
                            u + f.du + dx,
                            v + f.dv + dy
                        );
                    }
                }
            }
        }
        // Identity conversion returns the same image.
        assert_eq!(convert_skin(&wide, SkinModel::Wide, SkinModel::Wide), wide);
    }

    #[test]
    fn default_model_matches_java_uuid_hash() {
        // Reference values computed with Java:
        //   UUID.nameUUIDFromBytes(("OfflinePlayer:" + name).getBytes()).hashCode()
        //   then Math.floorMod(hash, 18); indices 0-8 are slim, 9-17 wide.
        let cases = [
            ("369e686c-cf14-3b96-ada2-1f9bc3277d8e", 3),  // offline "v4uxx_" → slim
            ("f3d28cb0-7225-3cb1-baeb-2dadd2be89ae", 14), // offline "Tester" → wide
            ("36532b5e-c442-3dbb-a24c-c7e55d0f979a", 4),  // offline "Alex" → slim
            ("00000000-0000-0000-0000-000000000000", 0),  // slim
            ("ffffffff-ffff-ffff-ffff-ffffffffffff", 0),  // hilo = 0 → index 0 → slim
        ];
        for (uuid, idx) in cases {
            let expected = if idx < 9 { SkinModel::Slim } else { SkinModel::Wide };
            assert_eq!(default_model_for_uuid(uuid), expected, "uuid {uuid} index {idx}");
        }
        // No dashes and 32-hex form give the same answer.
        assert_eq!(
            default_model_for_uuid("f3d28cb072253cb1baeb2dadd2be89ae"),
            default_model_for_uuid("f3d28cb0-7225-3cb1-baeb-2dadd2be89ae")
        );
        assert_eq!(
            default_model_for_uuid(&crate::auth::offline_uuid("v4uxx_")),
            SkinModel::Slim
        );
        assert_eq!(
            default_model_for_uuid(&crate::auth::offline_uuid("Tester")),
            SkinModel::Wide
        );
        // Garbage falls back to wide.
        assert_eq!(default_model_for_uuid("nope"), SkinModel::Wide);
    }

    #[test]
    fn pack_contains_meta_and_all_default_skin_textures() {
        let png = encode_skin(&solid_wide()).unwrap();
        let bytes = build_pack(&png, Some(104)).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        names.sort();
        assert!(names.contains(&"pack.mcmeta".to_string()));
        assert!(names.contains(&"assets/minecraft/textures/entity/player/wide/steve.png".to_string()));
        assert!(names.contains(&"assets/minecraft/textures/entity/player/slim/zuri.png".to_string()));
        assert!(names.contains(&"assets/minecraft/textures/entity/steve.png".to_string()));
        assert!(names.contains(&"assets/minecraft/textures/entity/alex.png".to_string()));
        // 1 meta + 9 names * 2 models + 2 legacy textures
        assert_eq!(archive.len(), 21);

        let mut meta = String::new();
        archive.by_name("pack.mcmeta").unwrap().read_to_string(&mut meta).unwrap();
        let v: serde_json::Value = serde_json::from_str(&meta).unwrap();
        assert_eq!(v["pack"]["pack_format"], 104);
        // Minecraft 1.21.9+/26.x requires the new range fields, and they must
        // agree with supported_formats.
        assert_eq!(v["pack"]["min_format"], 15);
        assert_eq!(v["pack"]["max_format"], 104);
        assert_eq!(v["pack"]["supported_formats"]["min_inclusive"], 15);
        assert_eq!(v["pack"]["supported_formats"]["max_inclusive"], 104);
        // Textures are byte-identical to the provided PNG.
        let mut tex = Vec::new();
        archive.by_name("assets/minecraft/textures/entity/player/slim/ari.png").unwrap().read_to_end(&mut tex).unwrap();
        assert_eq!(tex, png);
    }

    #[test]
    fn pack_meta_uses_old_schema_for_old_formats_and_both_for_new() {
        let png = encode_skin(&solid_wide()).unwrap();
        let meta_of = |format: Option<u32>| -> serde_json::Value {
            let bytes = build_pack(&png, format).unwrap();
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
            let mut meta = String::new();
            archive.by_name("pack.mcmeta").unwrap().read_to_string(&mut meta).unwrap();
            serde_json::from_str::<serde_json::Value>(&meta).unwrap()["pack"].clone()
        };

        // 1.20.x (old schema only, no new fields).
        let v = meta_of(Some(15));
        assert_eq!(v["pack_format"], 15);
        assert_eq!(v["supported_formats"]["min_inclusive"], 15);
        assert_eq!(v["supported_formats"]["max_inclusive"], 15);
        assert!(v.get("min_format").is_none());

        // 1.19.3 / 1.19.4 (below the multi-version minimum of 15).
        let v = meta_of(Some(12));
        assert_eq!(v["pack_format"], 12);
        assert_eq!(v["supported_formats"]["min_inclusive"], 12);
        assert!(v.get("min_format").is_none());

        // 1.21.8 (last pre-minor format, old schema is enough).
        let v = meta_of(Some(64));
        assert_eq!(v["pack_format"], 64);
        assert_eq!(v["supported_formats"]["min_inclusive"], 15);
        assert_eq!(v["supported_formats"]["max_inclusive"], 64);
        assert!(v.get("min_format").is_none());

        // 26.4.1 and any later new-style format: both schemas, consistent.
        for f in [65u32, 104, 130] {
            let v = meta_of(Some(f));
            assert_eq!(v["pack_format"], f);
            assert_eq!(v["min_format"], 15);
            assert_eq!(v["max_format"], f);
            assert_eq!(v["supported_formats"]["min_inclusive"], 15);
            assert_eq!(v["supported_formats"]["max_inclusive"], f);
        }

        // Unknown jar: conservative 15..15 fallback.
        let v = meta_of(None);
        assert_eq!(v["pack_format"], 15);
        assert_eq!(v["supported_formats"]["max_inclusive"], 15);
    }

    #[test]
    fn options_txt_toggle_adds_and_removes_only_our_pack() {
        let dir = std::env::temp_dir().join(format!("ferrum-skin-options-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("options.txt"),
            "version:3955\nresourcePacks:[\"vanilla\",\"fabric\"]\nlang:en_us\n",
        )
        .unwrap();

        update_options(&dir, true).unwrap();
        let text = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        assert!(text.contains("resourcePacks:[\"vanilla\",\"fabric\",\"file/ferrum-offline-skin.zip\"]"), "{text}");
        assert!(text.contains("lang:en_us"));
        assert!(text.ends_with('\n'));

        // Enabling again is a no-op.
        update_options(&dir, true).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("options.txt")).unwrap(), text);

        update_options(&dir, false).unwrap();
        let text = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        assert!(text.contains("resourcePacks:[\"vanilla\",\"fabric\"]"), "{text}");
        assert!(!text.contains(PACK_REF));

        // Without an existing options.txt, enabling creates one; disabling leaves nothing behind.
        let empty_dir = dir.join("fresh");
        std::fs::create_dir_all(&empty_dir).unwrap();
        update_options(&empty_dir, false).unwrap();
        assert!(!empty_dir.join("options.txt").exists());
        update_options(&empty_dir, true).unwrap();
        let text = std::fs::read_to_string(empty_dir.join("options.txt")).unwrap();
        assert_eq!(text, "resourcePacks:[\"file/ferrum-offline-skin.zip\"]\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_for_launch_writes_pack_and_cleanup_removes_it() {
        let dir = std::env::temp_dir().join(format!("ferrum-skin-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = encode_skin(&solid_wide()).unwrap();
        let uuid = "f3d28cb072253cb1baeb2dadd2be89ae"; // offline "Tester" → wide default
        assert_eq!(default_model_for_uuid(uuid), SkinModel::Wide);

        // Slim skin on a wide-default UUID: converted automatically.
        let report = apply_for_launch(&dir, "no-such-version", Some(uuid), Some(&png), SkinModel::Slim)
            .unwrap()
            .unwrap();
        assert!(report.converted);
        assert_eq!(report.model, SkinModel::Wide);
        assert_eq!(report.requested, SkinModel::Slim);
        let pack_path = dir.join("resourcepacks").join(PACK_FILE);
        assert!(pack_path.is_file());
        let opts = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        assert!(opts.contains(PACK_REF));
        // The pack holds the converted (wide) skin, which round-trips to the
        // same pixels the direct conversion produces.
        let pack_bytes = std::fs::read(&pack_path).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(pack_bytes)).unwrap();
        let mut tex = Vec::new();
        archive
            .by_name("assets/minecraft/textures/entity/player/wide/steve.png")
            .unwrap()
            .read_to_end(&mut tex)
            .unwrap();
        let packaged = decode_skin(&tex).unwrap();
        let direct = convert_skin(&decode_skin(&png).unwrap(), SkinModel::Slim, SkinModel::Wide);
        assert_eq!(packaged, direct);

        // Launching a Microsoft account (no offline UUID) cleans everything up.
        let report = apply_for_launch(&dir, "no-such-version", None, Some(&png), SkinModel::Wide).unwrap();
        assert!(report.is_none());
        assert!(!pack_path.exists());
        let opts = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        assert!(!opts.contains(PACK_REF));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_roundtrip_preserves_pixels() {
        let img = solid_wide();
        assert_eq!(png_roundtrip(&img), img);
    }
}
