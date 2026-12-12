use axum::{
    body::Body,
    extract::{Path as AxumPath, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::Utc;
use ico::{IconDir, IconDirEntry, IconImage, ResourceType};
use image::imageops::FilterType;
use image::ImageFormat;
use percent_encoding::percent_decode_str;
use rand::Rng;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{Cursor, Read, Seek, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::drpl::{prepare_code_with_precompiled_drpl, EPL_KEYWORDS};
use crate::state::{now_ms, AppState};

const STANDALONE_APP_TEMPLATE: &str = include_str!("../templates/standalone_app.html");

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildUploadedFile {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BuildAppMetadata {
    pub id: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub code: String,
    pub version: Option<String>,
    pub author_name: Option<String>,
    pub icon_url: Option<String>,
    pub category: Option<String>,
    pub web_url: Option<String>,
    pub uploaded_files: Option<Vec<BuildUploadedFile>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildPlatform {
    Epl,
    Windows,
    Macos,
    Linux,
    Android,
    Ios,
}

impl BuildPlatform {
    pub fn as_upper(&self) -> &'static str {
        match self {
            Self::Epl => "EPL",
            Self::Windows => "WINDOWS",
            Self::Macos => "MACOS",
            Self::Linux => "LINUX",
            Self::Android => "ANDROID",
            Self::Ios => "IOS",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildJob {
    pub id: String,
    pub project_id: String,
    pub platform: BuildPlatform,
    pub version: String,
    pub status: String,
    pub progress: u8,
    pub status_message: String,
    pub logs: Vec<String>,
    pub file_path: Option<PathBuf>,
    pub file_name: Option<String>,
    pub file_size: Option<u64>,
    pub mime_type: Option<String>,
    pub download_url: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
}

struct PreparedIconAssets {
    data_uri: String,
    png_buffer: Vec<u8>,
    png_base64: String,
    png_path: PathBuf,
    ico_path: PathBuf,
}

struct ZipEntry {
    name: String,
    content: Vec<u8>,
    mode: u32,
}

fn sanitize_name(name: &str) -> String {
    static MULTI_US: OnceLock<Regex> = OnceLock::new();
    let multi_us = MULTI_US.get_or_init(|| Regex::new(r"_+").unwrap());
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let collapsed = multi_us.replace_all(&replaced, "_").into_owned();
    if collapsed.is_empty() {
        "EPL_App".to_string()
    } else {
        collapsed
    }
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn get_timestamp() -> String {
    Utc::now().format("%H:%M:%S").to_string()
}

fn build_fallback_icon_svg(title: &str) -> String {
    let ch = title
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "E".to_string());
    let initial = escape_xml(&ch);
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#10b981"/>
      <stop offset="100%" stop-color="#047857"/>
    </linearGradient>
  </defs>
  <rect width="256" height="256" rx="56" fill="#0d1117"/>
  <rect x="14" y="14" width="228" height="228" rx="46" fill="url(#g)"/>
  <text x="128" y="136" font-family="sans-serif" font-weight="800" font-size="122" fill="#062118" dominant-baseline="middle" text-anchor="middle">{initial}</text>
</svg>"##
    )
}

fn rasterize_svg_to_256_png(svg_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut opt = resvg::usvg::Options::default();
    opt.fontdb_mut().load_system_fonts();
    let tree = resvg::usvg::Tree::from_data(svg_bytes, &opt).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(256, 256)?;
    let size = tree.size();
    let sx = 256.0 / size.width().max(1.0);
    let sy = 256.0 / size.height().max(1.0);
    let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap.encode_png().ok()
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || oct[0] == 0
                || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64)
                || (oct[0] == 198 && (oct[1] & 0b1111_1110) == 18)
                || oct[0] >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
                || (seg0 == 0x2001 && v6.segments()[1] == 0x0db8)
        }
    }
}

async fn fetch_safe_public_icon_bytes(icon_url: &str) -> Option<(Vec<u8>, bool)> {
    const MAX_ICON_BYTES: usize = 6 * 1024 * 1024;
    let mut current_url = reqwest::Url::parse(icon_url).ok()?;

    for _hop in 0..=3 {
        if !matches!(current_url.scheme(), "http" | "https") {
            return None;
        }
        if !current_url.username().is_empty() || current_url.password().is_some() {
            return None;
        }
        let host = current_url.host_str()?.trim().to_ascii_lowercase();
        if host.is_empty()
            || host == "localhost"
            || host.ends_with(".localhost")
            || host.ends_with(".local")
            || host.ends_with(".internal")
        {
            return None;
        }
        let port = current_url.port_or_known_default()?;
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .ok()?
            .collect();
        if addrs.is_empty() || addrs.iter().any(|addr| is_disallowed_ip(addr.ip())) {
            return None;
        }

        let pinned_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve(host.as_str(), addrs[0])
            .timeout(Duration::from_millis(4000))
            .build()
            .ok()?;

        let mut resp = pinned_client.get(current_url.clone()).send().await.ok()?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())?;
            current_url = current_url.join(loc).ok()?;
            continue;
        }
        if !resp.status().is_success() {
            return None;
        }
        if resp
            .content_length()
            .is_some_and(|len| len >= MAX_ICON_BYTES as u64)
        {
            return None;
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.ok()? {
            if buf.len().saturating_add(chunk.len()) >= MAX_ICON_BYTES {
                return None;
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            return None;
        }
        return Some((buf, ct.contains("svg")));
    }
    None
}

fn convert_source_to_256_png(source_bytes: &[u8], is_svg_hint: bool) -> Option<Vec<u8>> {
    let trimmed = std::str::from_utf8(source_bytes).ok().map(str::trim_start);
    let looks_like_svg = is_svg_hint
        || trimmed.is_some_and(|s| s.starts_with("<svg") || s.starts_with("<?xml"));

    if looks_like_svg {
        if let Some(png) = rasterize_svg_to_256_png(source_bytes) {
            return Some(png);
        }
    }

    let img = image::load_from_memory(source_bytes).ok()?;
    let resized = img.resize_to_fill(256, 256, FilterType::Lanczos3);
    let mut out = Cursor::new(Vec::new());
    resized.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

fn generate_multi_res_ico(png_bytes: &[u8], ico_path: &Path) -> Result<(), String> {
    let img = image::load_from_memory(png_bytes).map_err(|e| e.to_string())?;
    let mut icon_dir = IconDir::new(ResourceType::Icon);
    for size in [64u32, 48, 32, 16] {
        let resized = img.resize_exact(size, size, FilterType::Lanczos3).to_rgba8();
        let icon_img = IconImage::from_rgba_data(size, size, resized.into_raw());
        let entry = IconDirEntry::encode(&icon_img).map_err(|e| e.to_string())?;
        icon_dir.add_entry(entry);
    }
    let mut file = fs::File::create(ico_path).map_err(|e| e.to_string())?;
    icon_dir.write(&mut file).map_err(|e| e.to_string())?;
    Ok(())
}

async fn prepare_app_icon_assets(
    _http: &reqwest::Client,
    out_dir: &Path,
    dist_dir: &Path,
    app: &BuildAppMetadata,
    logs: &mut Vec<String>,
) -> PreparedIconAssets {
    let png_path = out_dir.join("icon.png");
    let ico_path = out_dir.join("app.ico");
    let fallback_svg = build_fallback_icon_svg(&app.title);

    let icon_url = app.icon_url.as_deref().unwrap_or("").trim();
    let mut source_buf: Option<Vec<u8>> = None;
    let mut is_svg = false;

    if icon_url.starts_with("data:image/") {
        static DATA_URI_RE: OnceLock<Regex> = OnceLock::new();
        let re = DATA_URI_RE
            .get_or_init(|| Regex::new(r"^data:image/([a-zA-Z0-9+.-]+)(;base64)?,([\s\S]+)$").unwrap());
        if let Some(caps) = re.captures(icon_url) {
            let subtype = caps[1].to_lowercase();
            is_svg = subtype.contains("svg");
            let is_b64 = caps.get(2).is_some();
            let payload = &caps[3];
            if is_b64 {
                let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
                source_buf = B64.decode(clean.as_bytes()).ok();
            } else {
                source_buf = Some(
                    percent_decode_str(payload)
                        .decode_utf8_lossy()
                        .as_bytes()
                        .to_vec(),
                );
            }
        }
    } else if icon_url.starts_with('/') {
        let rel = icon_url.trim_start_matches('/');
        let safe_rel = Path::new(rel)
            .components()
            .filter(|c| matches!(c, std::path::Component::Normal(_)))
            .collect::<PathBuf>();
        let public_file = Path::new("public").join(&safe_rel);
        let dist_file = dist_dir.join(&safe_rel);
        let resolved_file = if public_file.exists() {
            Some(public_file)
        } else if dist_file.exists() {
            Some(dist_file)
        } else {
            None
        };
        if let Some(local_file) = resolved_file {
            if let Ok(bytes) = fs::read(&local_file) {
                is_svg = local_file
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
                source_buf = Some(bytes);
            }
        } else {
            // Embedded fallbacks ensure default icons still bundle inside serverless environments
            // where `public/` is served on the CDN rather than mounted in the backend filesystem.
            const EMBEDDED_FAVICON_PNG: &[u8] = include_bytes!("../../public/favicon.png");
            const EMBEDDED_FAVICON_SVG: &[u8] = include_bytes!("../../public/favicon.svg");
            let safe_rel_str = safe_rel.to_string_lossy().replace('\\', "/");
            if safe_rel_str == "favicon.png" || safe_rel_str == "assets/favicon.png" {
                is_svg = false;
                source_buf = Some(EMBEDDED_FAVICON_PNG.to_vec());
            } else if safe_rel_str == "favicon.svg" {
                is_svg = true;
                source_buf = Some(EMBEDDED_FAVICON_SVG.to_vec());
            }
        }
    } else if icon_url.to_lowercase().starts_with("http://")
        || icon_url.to_lowercase().starts_with("https://")
    {
        if let Some((bytes, svg_ct)) = fetch_safe_public_icon_bytes(icon_url).await {
            is_svg = svg_ct;
            source_buf = Some(bytes);
        } else {
            logs.push(
                "Could not safely fetch remote icon URL in time; using generated project emblem icon."
                    .to_string(),
            );
        }
    }

    if source_buf.as_ref().is_none_or(|b| b.is_empty()) {
        source_buf = Some(fallback_svg.as_bytes().to_vec());
        is_svg = true;
    }

    let png_buffer = source_buf
        .as_deref()
        .and_then(|b| convert_source_to_256_png(b, is_svg))
        .or_else(|| convert_source_to_256_png(fallback_svg.as_bytes(), true))
        .unwrap_or_else(|| {
            // Minimal 1x1 emerald PNG fallback
            B64.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
                .unwrap()
        });

    let _ = fs::write(&png_path, &png_buffer);

    match generate_multi_res_ico(&png_buffer, &ico_path) {
        Ok(()) => logs.push(
            "Project icon embedded into native 256px PNG and multi-res Windows .ICO.".to_string(),
        ),
        Err(e) => logs.push(format!("Note: .ICO conversion warning ({e}).")),
    }

    let png_base64 = B64.encode(&png_buffer);
    let data_uri = format!("data:image/png;base64,{png_base64}");

    PreparedIconAssets {
        data_uri,
        png_buffer,
        png_base64,
        png_path,
        ico_path,
    }
}

pub fn generate_standalone_app_html(
    app: &BuildAppMetadata,
    icon_data_uri_override: Option<&str>,
) -> String {
    let title = if app.title.is_empty() {
        "EPL Application"
    } else {
        &app.title
    };
    let safe_title = escape_xml(title);
    let raw_code = &app.code;
    let (processed_code, drpl_blocks) = prepare_code_with_precompiled_drpl(raw_code);

    let safe_icon_override = icon_data_uri_override
        .map(str::trim)
        .filter(|s| s.starts_with("data:image/png;base64,"))
        .map(ToString::to_string);
    let icon_href = safe_icon_override
        .or_else(|| {
            app.icon_url
                .as_deref()
                .map(str::trim)
                .filter(|s| {
                    let lower = s.to_ascii_lowercase();
                    (lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || lower.starts_with("data:image/png;")
                        || lower.starts_with("data:image/jpeg;")
                        || lower.starts_with("data:image/jpg;")
                        || lower.starts_with("data:image/webp;")
                        || lower.starts_with("data:image/gif;"))
                        && !s.contains(['"', '\'', '<', '>', '\r', '\n'])
                })
                .map(escape_xml)
        })
        .unwrap_or_else(|| {
            let fallback_svg = build_fallback_icon_svg(title);
            let encoded = percent_encoding::utf8_percent_encode(
                &fallback_svg,
                percent_encoding::NON_ALPHANUMERIC,
            );
            format!("data:image/svg+xml;utf8,{encoded}")
        });

    let uploaded_files = app.uploaded_files.as_deref().unwrap_or(&[]);
    let manifest_json = serde_json::to_string(&json!({
        "format": "epl-project-v2",
        "title": title,
        "version": app.version.as_deref().unwrap_or("1.0.0"),
        "authorName": app.author_name.as_deref().unwrap_or("EPL Creator"),
        "description": app.description.as_deref().unwrap_or(""),
        "category": app.category.as_deref().unwrap_or("app"),
        "uploadedFiles": uploaded_files,
        "code": raw_code
    }))
    .unwrap_or_else(|_| "{}".to_string());

    static END_SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
    let end_script_re = END_SCRIPT_RE.get_or_init(|| Regex::new(r"(?i)</script").unwrap());
    let safe_manifest_json = end_script_re
        .replace_all(&manifest_json, "<\\/script")
        .replace('<', "\\u003c");
    let escape_script_json = |s: String| s.replace('<', "\\u003c");
    let escaped_processed_code = escape_script_json(
        serde_json::to_string(&processed_code).unwrap_or_else(|_| "\"\"".to_string()),
    );
    let escaped_drpl_blocks = escape_script_json(
        serde_json::to_string(&drpl_blocks).unwrap_or_else(|_| "[]".to_string()),
    );
    let escaped_uploaded_files = escape_script_json(
        serde_json::to_string(&uploaded_files).unwrap_or_else(|_| "[]".to_string()),
    );
    let escaped_keywords = escape_script_json(
        serde_json::to_string(EPL_KEYWORDS).unwrap_or_else(|_| "[]".to_string()),
    );

    STANDALONE_APP_TEMPLATE
        .replace("__EPL_SAFE_TITLE__", &safe_title)
        .replace("__EPL_ICON_HREF__", &icon_href.replace('"', "&quot;"))
        .replace("__EPL_PROJECT_MANIFEST__", &safe_manifest_json)
        .replace("__EPL_PROCESSED_CODE__", &escaped_processed_code)
        .replace("__EPL_DRPL_BLOCKS__", &escaped_drpl_blocks)
        .replace("__EPL_UPLOADED_FILES__", &escaped_uploaded_files)
        .replace("__EPL_KEYWORDS__", &escaped_keywords)
}

pub fn validate_pe_executable(file_path: &Path) -> Result<u64, String> {
    let meta = fs::metadata(file_path).map_err(|e| e.to_string())?;
    let size = meta.len();
    if size < 5000 {
        return Err(format!(
            "Executable file size is unexpectedly small ({size} bytes)"
        ));
    }
    let mut f = fs::File::open(file_path).map_err(|e| e.to_string())?;
    let mut hdr = [0u8; 2];
    f.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if hdr != [0x4D, 0x5A] {
        return Err("File is missing valid MS-DOS/Windows MZ header signature".to_string());
    }
    Ok(size)
}

pub fn validate_zip_archive(file_path: &Path) -> Result<u16, String> {
    let mut f = fs::File::open(file_path).map_err(|e| e.to_string())?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    if size < 22 {
        return Err(format!(
            "File too small to be a valid ZIP archive ({size} bytes)"
        ));
    }
    let mut start_hdr = [0u8; 4];
    f.read_exact(&mut start_hdr).map_err(|e| e.to_string())?;
    let start_sig = u32::from_le_bytes(start_hdr);
    if start_sig != 0x0403_4b50 {
        return Err(format!(
            "Invalid ZIP header signature (got 0x{start_sig:x}, expected 0x04034b50)"
        ));
    }

    let search_len = (size as usize).min(1024);
    let mut tail = vec![0u8; search_len];
    f.seek(std::io::SeekFrom::End(-(search_len as i64)))
        .map_err(|e| e.to_string())?;
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;

    let mut eocd_idx: Option<usize> = None;
    for i in (0..=search_len - 22).rev() {
        if u32::from_le_bytes([tail[i], tail[i + 1], tail[i + 2], tail[i + 3]]) == 0x0605_4b50 {
            eocd_idx = Some(i);
            break;
        }
    }
    let Some(idx) = eocd_idx else {
        return Err("End of Central Directory (EOCD) record not found".to_string());
    };
    let entry_count = u16::from_le_bytes([tail[idx + 10], tail[idx + 11]]);
    Ok(entry_count)
}

fn write_zip_file(target_path: &Path, entries: Vec<ZipEntry>) -> Result<u64, String> {
    let file = fs::File::create(target_path).map_err(|e| e.to_string())?;
    let mut writer = ZipWriter::new(file);
    for entry in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9))
            .unix_permissions(entry.mode);
        writer
            .start_file(&entry.name, options)
            .map_err(|e| e.to_string())?;
        writer.write_all(&entry.content).map_err(|e| e.to_string())?;
    }
    writer.finish().map_err(|e| e.to_string())?;
    let meta = fs::metadata(target_path).map_err(|e| e.to_string())?;
    Ok(meta.len())
}

async fn resolve_makensis_command() -> Result<String, String> {
    if let Ok(out) = tokio::process::Command::new("makensis")
        .arg("-VERSION")
        .output()
        .await
    {
        if out.status.success() {
            return Ok("makensis".to_string());
        }
    }
    let mut candidates: Vec<String> = vec![
        "bin/makensis".to_string(),
        "bin/makensis.exe".to_string(),
        "/usr/bin/makensis".to_string(),
        r"C:\Program Files (x86)\NSIS\makensis.exe".to_string(),
        r"C:\Program Files\NSIS\makensis.exe".to_string(),
    ];
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        candidates.push(format!(r"{local_app}\Programs\NSIS\makensis.exe"));
    }
    for c in candidates {
        if Path::new(&c).exists() {
            return Ok(c);
        }
    }
    Err("Nullsoft Compiler (makensis) binary not found".to_string())
}

struct BuildOutput {
    file_path: PathBuf,
    file_name: String,
    file_size: u64,
    mime_type: &'static str,
}

fn build_direct_epl_package(
    out_dir: &Path,
    app: &BuildAppMetadata,
    icon: &PreparedIconAssets,
    log_cb: &mut dyn FnMut(&str),
) -> Result<BuildOutput, String> {
    let slug = sanitize_name(&app.title);
    let file_name = format!("{slug}.epl.html");
    let file_path = out_dir.join(&file_name);

    log_cb(&format!(
        "Generating Direct EPL Project App \"{file_name}\" with full EPL + DRPL runtime & embedded project icon..."
    ));
    let html = generate_standalone_app_html(app, Some(&icon.data_uri));
    fs::write(&file_path, html.as_bytes()).map_err(|e| e.to_string())?;
    let size = fs::metadata(&file_path).map_err(|e| e.to_string())?.len();
    log_cb(&format!(
        "Direct EPL Project ready: {file_name} ({:.1} KB).",
        size as f64 / 1024.0
    ));
    Ok(BuildOutput {
        file_path,
        file_name,
        file_size: size,
        mime_type: "text/html",
    })
}

async fn build_windows_executable(
    out_dir: &Path,
    app: &BuildAppMetadata,
    icon: &PreparedIconAssets,
    logs: &mut Vec<String>,
) -> Result<BuildOutput, String> {
    let slug = sanitize_name(&app.title);
    let file_name = format!("{slug}.exe");
    let file_path = out_dir.join(&file_name);

    logs.push(format!(
        "Compiling standalone Windows Executable (.exe) for \"{}\"...",
        app.title
    ));

    let app_html = generate_standalone_app_html(app, Some(&icon.data_uri));
    let temp_dir = out_dir.join("win_build_src");
    fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;

    fs::write(temp_dir.join("app.html"), app_html.as_bytes()).map_err(|e| e.to_string())?;
    fs::write(temp_dir.join("app.epl"), app.code.as_bytes()).map_err(|e| e.to_string())?;
    fs::copy(&icon.png_path, temp_dir.join("icon.png")).map_err(|e| e.to_string())?;

    let has_ico = icon.ico_path.exists();
    if has_ico {
        let _ = fs::copy(&icon.ico_path, temp_dir.join("app.ico"));
    }

    let icon_directive = if has_ico { r#"Icon "app.ico""# } else { "" };
    let sanitize_nsis_text = |raw: &str, fallback: &str| -> String {
        let cleaned: String = raw
            .chars()
            .filter(|c| !c.is_control() && !matches!(c, '"' | '$' | '\\' | '%'))
            .collect();
        let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if trimmed.is_empty() {
            fallback.to_string()
        } else {
            trimmed
        }
    };
    let sanitize_vi_version = |raw: Option<&str>| -> String {
        let mut nums: Vec<u16> = raw
            .unwrap_or("")
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<u16>().ok())
            .take(4)
            .collect();
        while nums.len() < 4 {
            nums.push(if nums.is_empty() { 1 } else { 0 });
        }
        format!("{}.{}.{}.{}", nums[0], nums[1], nums[2], nums[3])
    };
    let clean_title = sanitize_nsis_text(&app.title, "EPL Application");
    let clean_author = sanitize_nsis_text(
        app.author_name.as_deref().unwrap_or("EPL Community"),
        "EPL Community",
    );
    let version = sanitize_vi_version(app.version.as_deref());
    let out_file_str = file_path.to_string_lossy();

    let nsi_script = format!(
        r#"!define APPNAME "{clean_title}"
!define APPSLUG "{slug}"
!define VERSION "{version}"

Name "${{APPNAME}}"
OutFile "{out_file_str}"
{icon_directive}
RequestExecutionLevel user
SilentInstall silent
AutoCloseWindow true
ShowInstDetails nevershow

VIProductVersion "{version}"
VIAddVersionKey "ProductName" "${{APPNAME}}"
VIAddVersionKey "CompanyName" "{clean_author}"
VIAddVersionKey "FileDescription" "${{APPNAME}} - Standalone Windows Application"
VIAddVersionKey "FileVersion" "{version}"

Section
  CreateDirectory "$LOCALAPPDATA\EPL_Studio\Apps\${{APPSLUG}}"
  SetOutPath "$LOCALAPPDATA\EPL_Studio\Apps\${{APPSLUG}}"
  File "app.html"
  File "app.epl"
  File "icon.png"

  IfFileExists "$PROGRAMFILES64\Microsoft\Edge\Application\msedge.exe" 0 +3
    Exec '"$PROGRAMFILES64\Microsoft\Edge\Application\msedge.exe" --app="file://$LOCALAPPDATA\EPL_Studio\Apps\${{APPSLUG}}\app.html" --window-size=1280,800 --user-data-dir="$LOCALAPPDATA\EPL_Studio\Data\${{APPSLUG}}"'
    Goto done
  IfFileExists "$PROGRAMFILES32\Microsoft\Edge\Application\msedge.exe" 0 +3
    Exec '"$PROGRAMFILES32\Microsoft\Edge\Application\msedge.exe" --app="file://$LOCALAPPDATA\EPL_Studio\Apps\${{APPSLUG}}\app.html" --window-size=1280,800 --user-data-dir="$LOCALAPPDATA\EPL_Studio\Data\${{APPSLUG}}"'
    Goto done
  IfFileExists "$PROGRAMFILES64\Google\Chrome\Application\chrome.exe" 0 +3
    Exec '"$PROGRAMFILES64\Google\Chrome\Application\chrome.exe" --app="file://$LOCALAPPDATA\EPL_Studio\Apps\${{APPSLUG}}\app.html" --window-size=1280,800 --user-data-dir="$LOCALAPPDATA\EPL_Studio\Data\${{APPSLUG}}"'
    Goto done
  IfFileExists "$LOCALAPPDATA\Google\Chrome\Application\chrome.exe" 0 +3
    Exec '"$LOCALAPPDATA\Google\Chrome\Application\chrome.exe" --app="file://$LOCALAPPDATA\EPL_Studio\Apps\${{APPSLUG}}\app.html" --window-size=1280,800 --user-data-dir="$LOCALAPPDATA\EPL_Studio\Data\${{APPSLUG}}"'
    Goto done

  ExecShell "open" "$LOCALAPPDATA\EPL_Studio\Apps\${{APPSLUG}}\app.html"
done:
SectionEnd
"#
    );

    let nsi_path = temp_dir.join("build.nsi");
    fs::write(&nsi_path, nsi_script.as_bytes()).map_err(|e| e.to_string())?;
    logs.push("Compiling PE32 GUI binary using Nullsoft Compiler (makensis)...".to_string());

    let makensis_cmd = resolve_makensis_command()
        .await
        .map_err(|e| format!("Windows binary compilation failed: {e}"))?;
    let output = tokio::process::Command::new(&makensis_cmd)
        .arg(&nsi_path)
        .current_dir(&temp_dir)
        .output()
        .await
        .map_err(|e| format!("Windows binary compilation failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "Windows binary compilation failed: {} {}",
            stderr.trim(),
            stdout.trim()
        ));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() && !stderr.contains("Processed") {
        logs.push(format!("Compiler note: {}", stderr.trim()));
    }

    let size = fs::metadata(&file_path).map_err(|e| e.to_string())?.len();
    logs.push(format!(
        "Windows Executable ready: {file_name} ({:.1} KB).",
        size as f64 / 1024.0
    ));
    Ok(BuildOutput {
        file_path,
        file_name,
        file_size: size,
        mime_type: "application/vnd.microsoft.portable-executable",
    })
}

fn build_macos_package(
    out_dir: &Path,
    app: &BuildAppMetadata,
    icon: &PreparedIconAssets,
    log_cb: &mut dyn FnMut(&str),
) -> Result<BuildOutput, String> {
    let slug = sanitize_name(&app.title);
    let file_name = format!("{slug}-macOS-App.zip");
    let file_path = out_dir.join(&file_name);

    log_cb(&format!(
        "Building macOS Application Bundle (.app) for \"{}\"...",
        app.title
    ));

    let standalone_html = generate_standalone_app_html(app, Some(&icon.data_uri));
    let ver = escape_xml(app.version.as_deref().unwrap_or("1.0.0"));
    let xml_title = escape_xml(&app.title);
    let bundle_id = slug.to_lowercase();

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>{xml_title}</string>
  <key>CFBundleDisplayName</key>
  <string>{xml_title}</string>
  <key>CFBundleIdentifier</key>
  <string>org.eplstudio.{bundle_id}</string>
  <key>CFBundleVersion</key>
  <string>{ver}</string>
  <key>CFBundleShortVersionString</key>
  <string>{ver}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleExecutable</key>
  <string>launcher</string>
  <key>CFBundleIconFile</key>
  <string>icon.png</string>
  <key>LSMinimumSystemVersion</key>
  <string>10.13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>"#
    );

    let mac_launcher = "#!/bin/bash\nDIR=\"$( cd \"$( dirname \"${BASH_SOURCE[0]}\" )\" && pwd )\"\nopen \"$DIR/../Resources/app.html\"\n";
    let finder_launcher = format!(
        "#!/bin/bash\nDIR=\"$( cd \"$( dirname \"${{BASH_SOURCE[0]}}\" )\" && pwd )\"\nopen \"$DIR/{slug}.app/Contents/Resources/app.html\"\n"
    );
    let readme = format!(
        "=====================================================\n{} for macOS\n=====================================================\n\nHOW TO LAUNCH:\n1. Double-click \"{slug}.app\" or \"Launch-macOS.command\".\n2. The application opens with its project icon and full EPL/DRPL runtime.\n",
        app.title
    );

    let app_root = format!("{slug}.app");
    let size = write_zip_file(
        &file_path,
        vec![
            ZipEntry {
                name: format!("{app_root}/Contents/Info.plist"),
                content: plist.into_bytes(),
                mode: 0o644,
            },
            ZipEntry {
                name: format!("{app_root}/Contents/MacOS/launcher"),
                content: mac_launcher.as_bytes().to_vec(),
                mode: 0o755,
            },
            ZipEntry {
                name: format!("{app_root}/Contents/Resources/app.html"),
                content: standalone_html.into_bytes(),
                mode: 0o644,
            },
            ZipEntry {
                name: format!("{app_root}/Contents/Resources/icon.png"),
                content: icon.png_buffer.clone(),
                mode: 0o644,
            },
            ZipEntry {
                name: format!("{app_root}/Contents/Resources/app.epl"),
                content: app.code.as_bytes().to_vec(),
                mode: 0o644,
            },
            ZipEntry {
                name: "Launch-macOS.command".to_string(),
                content: finder_launcher.into_bytes(),
                mode: 0o755,
            },
            ZipEntry {
                name: "README.txt".to_string(),
                content: readme.into_bytes(),
                mode: 0o644,
            },
        ],
    )?;

    log_cb(&format!(
        "macOS Application Bundle package ready: {file_name} ({:.1} KB).",
        size as f64 / 1024.0
    ));
    Ok(BuildOutput {
        file_path,
        file_name,
        file_size: size,
        mime_type: "application/zip",
    })
}

fn build_linux_package(
    out_dir: &Path,
    app: &BuildAppMetadata,
    icon: &PreparedIconAssets,
    log_cb: &mut dyn FnMut(&str),
) -> Result<BuildOutput, String> {
    let slug = sanitize_name(&app.title);
    let file_name = format!("{slug}-Linux-App.zip");
    let file_path = out_dir.join(&file_name);

    log_cb(&format!(
        "Building Linux Desktop Application package for \"{}\"...",
        app.title
    ));

    let standalone_html = generate_standalone_app_html(app, Some(&icon.data_uri));
    let launch_sh = r#"#!/bin/sh
HERE="$(dirname "$(readlink -f "${0}")")"
if which google-chrome >/dev/null 2>&1; then
  google-chrome --app="file://$HERE/app.html" --window-size=1280,800
elif which chromium-browser >/dev/null 2>&1; then
  chromium-browser --app="file://$HERE/app.html" --window-size=1280,800
elif which xdg-open >/dev/null 2>&1; then
  xdg-open "$HERE/app.html"
else
  firefox "$HERE/app.html"
fi
"#;
    let sanitize_single_line = |s: &str| -> String {
        s.chars()
            .map(|c| if c == '\r' || c == '\n' || c.is_control() { ' ' } else { c })
            .collect::<String>()
            .trim()
            .to_string()
    };
    let clean_title = sanitize_single_line(&app.title);
    let clean_desc = sanitize_single_line(
        app.description
            .as_deref()
            .unwrap_or("EPL Studio Application"),
    );
    let sh_escaped_title = clean_title.replace('\'', "'\"'\"'");
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName={clean_title}\nExec=sh -c '\"$(dirname \"%k\")/launch.sh\"'\nIcon={slug}\nCategories=Game;Development;Utility;\nComment={clean_desc}\nTerminal=false\n",
    );
    let install_sh = format!(
        "#!/bin/sh\nHERE=\"$(dirname \"$(readlink -f \"${{0}}\")\")\"\nmkdir -p ~/.local/share/applications/ ~/.local/share/icons/\ncp \"$HERE/icon.png\" ~/.local/share/icons/{slug}.png\nsed \"s|Exec=.*|Exec=$HERE/launch.sh|g;s|Icon=.*|Icon=$HOME/.local/share/icons/{slug}.png|g\" \"$HERE/{slug}.desktop\" > ~/.local/share/applications/{slug}.desktop\nchmod +x ~/.local/share/applications/{slug}.desktop\nprintf '%s\\n' '{sh_escaped_title} installed to desktop application menu!'\n",
    );

    let size = write_zip_file(
        &file_path,
        vec![
            ZipEntry {
                name: "launch.sh".to_string(),
                content: launch_sh.as_bytes().to_vec(),
                mode: 0o755,
            },
            ZipEntry {
                name: "install.sh".to_string(),
                content: install_sh.into_bytes(),
                mode: 0o755,
            },
            ZipEntry {
                name: format!("{slug}.desktop"),
                content: desktop.into_bytes(),
                mode: 0o755,
            },
            ZipEntry {
                name: "icon.png".to_string(),
                content: icon.png_buffer.clone(),
                mode: 0o644,
            },
            ZipEntry {
                name: "app.html".to_string(),
                content: standalone_html.into_bytes(),
                mode: 0o644,
            },
            ZipEntry {
                name: "app.epl".to_string(),
                content: app.code.as_bytes().to_vec(),
                mode: 0o644,
            },
        ],
    )?;

    log_cb(&format!(
        "Linux Desktop Application package ready: {file_name} ({:.1} KB).",
        size as f64 / 1024.0
    ));
    Ok(BuildOutput {
        file_path,
        file_name,
        file_size: size,
        mime_type: "application/zip",
    })
}

fn build_android_package(
    out_dir: &Path,
    app: &BuildAppMetadata,
    icon: &PreparedIconAssets,
    log_cb: &mut dyn FnMut(&str),
) -> Result<BuildOutput, String> {
    let slug = sanitize_name(&app.title);
    let file_name = format!("{slug}-Android-PWA.zip");
    let file_path = out_dir.join(&file_name);

    log_cb(&format!(
        "Building Android Application Package for \"{}\"...",
        app.title
    ));

    let standalone_html = generate_standalone_app_html(app, Some(&icon.data_uri));
    let manifest = serde_json::to_string_pretty(&json!({
        "name": app.title,
        "short_name": slug,
        "start_url": "./app.html",
        "display": "standalone",
        "orientation": "any",
        "background_color": "#09090b",
        "theme_color": "#10b981",
        "description": app.description.as_deref().unwrap_or("EPL Studio Application for Android"),
        "icons": [
            { "src": "./icon.png", "sizes": "256x256", "type": "image/png", "purpose": "any maskable" }
        ]
    }))
    .unwrap_or_default();

    let sw_js = format!(
        "self.addEventListener('install', (e) => {{\n  e.waitUntil(caches.open('{slug}-v1').then((cache) => cache.addAll(['./app.html', './icon.png', './manifest.json'])));\n}});\nself.addEventListener('fetch', (e) => {{\n  e.respondWith(caches.match(e.request).then((res) => res || fetch(e.request)));\n}});"
    );

    let size = write_zip_file(
        &file_path,
        vec![
            ZipEntry {
                name: "app.html".to_string(),
                content: standalone_html.into_bytes(),
                mode: 0o644,
            },
            ZipEntry {
                name: "icon.png".to_string(),
                content: icon.png_buffer.clone(),
                mode: 0o644,
            },
            ZipEntry {
                name: "manifest.json".to_string(),
                content: manifest.into_bytes(),
                mode: 0o644,
            },
            ZipEntry {
                name: "sw.js".to_string(),
                content: sw_js.into_bytes(),
                mode: 0o644,
            },
            ZipEntry {
                name: "app.epl".to_string(),
                content: app.code.as_bytes().to_vec(),
                mode: 0o644,
            },
        ],
    )?;

    log_cb(&format!(
        "Android Application package ready: {file_name} ({:.1} KB).",
        size as f64 / 1024.0
    ));
    Ok(BuildOutput {
        file_path,
        file_name,
        file_size: size,
        mime_type: "application/zip",
    })
}

fn build_ios_package(
    out_dir: &Path,
    app: &BuildAppMetadata,
    icon: &PreparedIconAssets,
    app_url: &str,
    log_cb: &mut dyn FnMut(&str),
) -> Result<BuildOutput, String> {
    let slug = sanitize_name(&app.title);
    let file_name = format!("{slug}.mobileconfig");
    let file_path = out_dir.join(&file_name);

    log_cb(&format!(
        "Generating iOS WebClip Profile for \"{}\" with embedded project icon...",
        app.title
    ));

    let uuid_payload = Uuid::new_v4().to_string().to_uppercase();
    let uuid_profile = Uuid::new_v4().to_string().to_uppercase();
    let app_id_or_slug = app.id.as_deref().unwrap_or(&slug);
    let base_url = app_url.trim_end_matches('/');
    let launch_url = app
        .web_url
        .clone()
        .unwrap_or_else(|| format!("{base_url}/player?id={app_id_or_slug}"));
    let xml_title = escape_xml(&app.title);
    let xml_url = escape_xml(&launch_url);
    let ident_slug = slug.to_lowercase();

    let mobile_config_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>PayloadContent</key>
  <array>
    <dict>
      <key>FullScreen</key>
      <true/>
      <key>Icon</key>
      <data>
        {}
      </data>
      <key>IsRemovable</key>
      <true/>
      <key>Label</key>
      <string>{xml_title}</string>
      <key>PayloadDescription</key>
      <string>Install {xml_title} to your iOS Home Screen</string>
      <key>PayloadDisplayName</key>
      <string>{xml_title} WebClip</string>
      <key>PayloadIdentifier</key>
      <string>org.eplstudio.{ident_slug}.webclip</string>
      <key>PayloadType</key>
      <string>com.apple.webClip.managed</string>
      <key>PayloadUUID</key>
      <string>{uuid_payload}</string>
      <key>PayloadVersion</key>
      <integer>1</integer>
      <key>Precomposed</key>
      <true/>
      <key>URL</key>
      <string>{xml_url}</string>
    </dict>
  </array>
  <key>PayloadDescription</key>
  <string>Installs {xml_title} application shortcut created with EPL Studio onto your device.</string>
  <key>PayloadDisplayName</key>
  <string>{xml_title}</string>
  <key>PayloadIdentifier</key>
  <string>org.eplstudio.{ident_slug}.profile</string>
  <key>PayloadOrganization</key>
  <string>EPL Studio</string>
  <key>PayloadRemovalDisallowed</key>
  <false/>
  <key>PayloadType</key>
  <string>Configuration</string>
  <key>PayloadUUID</key>
  <string>{uuid_profile}</string>
  <key>PayloadVersion</key>
  <integer>1</integer>
</dict>
</plist>"#,
        icon.png_base64
    );

    fs::write(&file_path, mobile_config_xml.as_bytes()).map_err(|e| e.to_string())?;
    let size = fs::metadata(&file_path).map_err(|e| e.to_string())?.len();
    log_cb(&format!(
        "iOS Configuration Profile generated: {file_name} ({:.1} KB).",
        size as f64 / 1024.0
    ));
    Ok(BuildOutput {
        file_path,
        file_name,
        file_size: size,
        mime_type: "application/x-apple-aspen-config",
    })
}

pub async fn create_build_job(
    state: Arc<AppState>,
    project_id: String,
    platform: BuildPlatform,
    version: String,
    app_data: BuildAppMetadata,
) -> Result<BuildJob, String> {
    let rand_suf: String = {
        const CH: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut rng = rand::thread_rng();
        (0..7)
            .map(|_| CH[rng.gen_range(0..CH.len())] as char)
            .collect()
    };
    let build_id = format!("build_{}_{rand_suf}", now_ms());
    let out_dir = state.config.builds_dir.join(&build_id);
    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;

    let ver = if version.is_empty() {
        "1.0.0".to_string()
    } else {
        version
    };

    let job = BuildJob {
        id: build_id.clone(),
        project_id,
        platform,
        version: ver.clone(),
        status: "preparing".to_string(),
        progress: 10,
        status_message: "Preparing project environment, icon & assets...".to_string(),
        logs: vec![
            format!(
                "[{}] Initializing build worker for target: {}",
                get_timestamp(),
                platform.as_upper()
            ),
            format!(
                "[{}] Target project: \"{}\" (v{})",
                get_timestamp(),
                app_data.title,
                ver
            ),
        ],
        file_path: None,
        file_name: None,
        file_size: None,
        mime_type: None,
        download_url: None,
        error: None,
        created_at: now_ms(),
    };

    state.build_jobs.insert(build_id.clone(), job.clone());

    if state.config.is_serverless {
        // Serverless runtimes may freeze right after responding, so finish the build inline.
        run_build_job(state.clone(), build_id.clone(), out_dir, platform, app_data).await;
        let finished = state
            .build_jobs
            .get(&build_id)
            .map(|j| j.clone())
            .unwrap_or(job);
        return Ok(finished);
    }

    let state_bg = state.clone();
    let build_id_bg = build_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        run_build_job(state_bg, build_id_bg, out_dir, platform, app_data).await;
    });

    Ok(job)
}

async fn run_build_job(
    state_bg: Arc<AppState>,
    build_id_bg: String,
    out_dir: PathBuf,
    platform: BuildPlatform,
    app_data: BuildAppMetadata,
) {
    let add_log = |st: &AppState, bid: &str, msg: &str| {
        if let Some(mut j) = st.build_jobs.get_mut(bid) {
            j.logs.push(format!("[{}] {msg}", get_timestamp()));
        }
    };

    let update_stage = |st: &AppState, bid: &str, status: &str, progress: u8, msg: &str| {
        if let Some(mut j) = st.build_jobs.get_mut(bid) {
            j.status = status.to_string();
            j.progress = progress;
            j.status_message = msg.to_string();
        }
    };

    update_stage(
        &state_bg,
        &build_id_bg,
        "installing",
        25,
        "Preparing project icon & pre-transpiling EPL / DRPL engine...",
    );
    add_log(
        &state_bg,
        &build_id_bg,
        "Preparing project icon assets (256px PNG & multi-res ICO)...",
    );

    let mut icon_logs = Vec::new();
    let icon_assets = prepare_app_icon_assets(
        &state_bg.http,
        &out_dir,
        &state_bg.config.dist_dir,
        &app_data,
        &mut icon_logs,
    )
    .await;
    for l in icon_logs {
        add_log(&state_bg, &build_id_bg, &l);
    }

    update_stage(
        &state_bg,
        &build_id_bg,
        "building",
        50,
        &format!("Compiling standalone runtime for {}...", platform.as_upper()),
    );
    add_log(
        &state_bg,
        &build_id_bg,
        "Bundling full EPL + DRPL interpreter, audio synth & uploaded project files...",
    );

    update_stage(
        &state_bg,
        &build_id_bg,
        "packaging",
        75,
        &format!("Packaging {} build...", platform.as_upper()),
    );
    add_log(
        &state_bg,
        &build_id_bg,
        &format!("Packaging distribution artifact for {}...", platform.as_upper()),
    );

    let mut pkg_logs = Vec::new();
    let build_res = match platform {
        BuildPlatform::Epl => build_direct_epl_package(&out_dir, &app_data, &icon_assets, &mut |m| {
            pkg_logs.push(m.to_string())
        }),
        BuildPlatform::Windows => {
            build_windows_executable(&out_dir, &app_data, &icon_assets, &mut pkg_logs).await
        }
        BuildPlatform::Macos => build_macos_package(&out_dir, &app_data, &icon_assets, &mut |m| {
            pkg_logs.push(m.to_string())
        }),
        BuildPlatform::Linux => build_linux_package(&out_dir, &app_data, &icon_assets, &mut |m| {
            pkg_logs.push(m.to_string())
        }),
        BuildPlatform::Android => build_android_package(&out_dir, &app_data, &icon_assets, &mut |m| {
            pkg_logs.push(m.to_string())
        }),
        BuildPlatform::Ios => build_ios_package(
            &out_dir,
            &app_data,
            &icon_assets,
            &state_bg.config.app_url,
            &mut |m| pkg_logs.push(m.to_string()),
        ),
    };

    for l in pkg_logs {
        add_log(&state_bg, &build_id_bg, &l);
    }

    match build_res {
        Ok(out) => {
            update_stage(
                &state_bg,
                &build_id_bg,
                "validating",
                90,
                "Validating output package integrity...",
            );
            add_log(&state_bg, &build_id_bg, "Validating generated build artifact...");

            let validation: Result<(), String> = (|| {
                if !out.file_path.exists() {
                    return Err("Validation failed: output file was not created".to_string());
                }
                let meta = fs::metadata(&out.file_path).map_err(|e| e.to_string())?;
                if meta.len() < 50 {
                    return Err(format!(
                        "Validation failed: output package is empty ({} bytes)",
                        meta.len()
                    ));
                }
                if out.file_name.ends_with(".exe") {
                    let pe_size = validate_pe_executable(&out.file_path)
                        .map_err(|e| format!("Windows Executable validation failed: {e}"))?;
                    add_log(
                        &state_bg,
                        &build_id_bg,
                        &format!("Windows PE Binary Validation passed ({:.1} KB).", pe_size as f64 / 1024.0),
                    );
                } else if out.file_name.ends_with(".zip") {
                    let entries = validate_zip_archive(&out.file_path)
                        .map_err(|e| format!("ZIP Archive validation failed: {e}"))?;
                    add_log(
                        &state_bg,
                        &build_id_bg,
                        &format!("ZIP Validation passed: {entries} valid entries."),
                    );
                }
                Ok(())
            })();

            match validation {
                Ok(()) => {
                    let dl_url = format!("/api/build/{build_id_bg}/download");
                    if let Some(mut j) = state_bg.build_jobs.get_mut(&build_id_bg) {
                        j.status = "completed".to_string();
                        j.progress = 100;
                        j.status_message = "Application build completed! Ready for download.".to_string();
                        j.file_path = Some(out.file_path);
                        j.file_name = Some(out.file_name);
                        j.file_size = Some(out.file_size);
                        j.mime_type = Some(out.mime_type.to_string());
                        j.download_url = Some(dl_url.clone());
                        j.logs.push(format!(
                            "[{}] Build completed successfully. Ready at {dl_url}",
                            get_timestamp()
                        ));
                    }
                }
                Err(e) => {
                    if let Some(mut j) = state_bg.build_jobs.get_mut(&build_id_bg) {
                        j.status = "failed".to_string();
                        j.progress = 100;
                        j.status_message = "Build failed".to_string();
                        j.error = Some(e.clone());
                        j.logs.push(format!("[{}] ERROR: {e}", get_timestamp()));
                    }
                }
            }
        }
        Err(e) => {
            tracing::error!("Build failed: {e}");
            if let Some(mut j) = state_bg.build_jobs.get_mut(&build_id_bg) {
                j.status = "failed".to_string();
                j.progress = 100;
                j.status_message = "Build failed".to_string();
                j.error = Some(e.clone());
                j.logs.push(format!("[{}] ERROR: {e}", get_timestamp()));
            }
        }
    }
}

pub fn cleanup_expired_builds(state: &AppState) {
    let cutoff = now_ms() - 2 * 60 * 60 * 1000;
    let expired: Vec<(String, Option<PathBuf>)> = state
        .build_jobs
        .iter()
        .filter(|entry| entry.created_at < cutoff)
        .map(|entry| (entry.id.clone(), entry.file_path.clone()))
        .collect();
    for (id, fp) in expired {
        if let Some(path) = fp {
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
        state.build_jobs.remove(&id);
    }
}

// ==================== HTTP HANDLERS ====================

pub async fn handle_build_create(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(project_id) = body.get("projectId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing projectId or platform parameter" })),
        )
            .into_response();
    };
    let Some(raw_platform) = body.get("platform").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing projectId or platform parameter" })),
        )
            .into_response();
    };

    let platform = match raw_platform {
        "ios-ipa" | "ios" => BuildPlatform::Ios,
        "source" | "direct" | "epl" => BuildPlatform::Epl,
        "windows" => BuildPlatform::Windows,
        "macos" => BuildPlatform::Macos,
        "linux" => BuildPlatform::Linux,
        "android" => BuildPlatform::Android,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!("Invalid platform: {other}. Allowed: epl, windows, macos, linux, android, ios")
                })),
            )
                .into_response();
        }
    };

    let version = body
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("1.0.0")
        .to_string();
    let app_data: BuildAppMetadata = body
        .get("appData")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_else(|| BuildAppMetadata {
            title: "EPL App".to_string(),
            code: String::new(),
            ..Default::default()
        });

    let is_serverless = state.config.is_serverless;
    match create_build_job(state, project_id.to_string(), platform, version, app_data).await {
        Ok(job) => {
            let mut payload = json!({
                "buildId": job.id,
                "status": job.status,
                "progress": job.progress,
                "statusMessage": job.status_message,
                "logs": job.logs,
                "downloadUrl": job.download_url,
                "fileName": job.file_name,
                "fileSize": job.file_size,
                "error": job.error
            });
            if is_serverless && job.status == "completed" {
                if let (Some(fp), Some(sz)) = (job.file_path.as_ref(), job.file_size) {
                    if sz <= 2_500_000 {
                        if let Ok(bytes) = tokio::fs::read(fp).await {
                            if let Some(obj) = payload.as_object_mut() {
                                obj.insert("fileBase64".to_string(), Value::String(B64.encode(bytes)));
                                obj.insert(
                                    "mimeType".to_string(),
                                    Value::String(
                                        job.mime_type
                                            .unwrap_or_else(|| "application/octet-stream".to_string()),
                                    ),
                                );
                            }
                        }
                    }
                }
            }
            Json(payload).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        )
            .into_response(),
    }
}

pub async fn handle_build_status(
    State(state): State<Arc<AppState>>,
    AxumPath(build_id): AxumPath<String>,
) -> impl IntoResponse {
    let Some(job) = state.build_jobs.get(&build_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Build job not found" })),
        )
            .into_response();
    };
    Json(json!({
        "buildId": job.id,
        "projectId": job.project_id,
        "platform": job.platform,
        "version": job.version,
        "status": job.status,
        "progress": job.progress,
        "statusMessage": job.status_message,
        "logs": job.logs,
        "downloadUrl": job.download_url,
        "fileName": job.file_name,
        "fileSize": job.file_size,
        "error": job.error
    }))
    .into_response()
}

pub async fn handle_build_download(
    State(state): State<Arc<AppState>>,
    AxumPath(build_id): AxumPath<String>,
) -> Response {
    let Some(job) = state.build_jobs.get(&build_id).map(|j| j.clone()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Build file not ready or job not found" })),
        )
            .into_response();
    };
    if job.status != "completed" {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Build file not ready or job not found" })),
        )
            .into_response();
    }
    let Some(ref file_path) = job.file_path else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Build file not ready or job not found" })),
        )
            .into_response();
    };
    if !file_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Build file expired or missing" })),
        )
            .into_response();
    }

    let safe_name: String = job
        .file_name
        .as_deref()
        .map(|n| {
            n.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '(' | ')' | ' ' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        })
        .unwrap_or_else(|| "app-build.zip".to_string());

    let bytes = match tokio::fs::read(file_path).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Error transmitting build file" })),
            )
                .into_response();
        }
    };

    let mime = job
        .mime_type
        .as_deref()
        .unwrap_or("application/octet-stream");

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{safe_name}\""),
        )
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
