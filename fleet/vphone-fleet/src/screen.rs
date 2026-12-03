//! The host side of a phone's screen, where vphone-cli's Mac app has `/v1/host/screen`:
//! `GET /phones/<id>/screen` (QMP `screendump` as PPM encoded to PNG on this host thread — never
//! compressing under QEMU's global lock — or raw PPM via `?format=ppm`, else vphoned's
//! `screen.screenshot`) and `POST /phones/<id>/input` (touch, keys and text through QMP, scaled
//! to the phone's `gfx-res`).

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use flate2::write::ZlibEncoder;
use flate2::{Compression, Crc};
use serde_json::{Value, json};

use crate::api::lock;
use crate::fleet::Fleet;
use crate::gateway::{Refused, wake_for_use};
use crate::host::{self, Qmp};

/// Fallback display size when a phone has no `gfx-res` file (3x iPhone 17 Pro Max).
const DEFAULT_WIDTH: u32 = 1290;
const DEFAULT_HEIGHT: u32 = 2796;
/// QEMU's absolute pointer axis runs 0 to this.
const AXIS_MAX: f64 = 32767.0;
/// `tools/qmp.py`'s timings: move, then press; hold a tap; a key's release (send-key holds
/// 100 ms) before the next key.
const BEFORE_PRESS: Duration = Duration::from_millis(50);
const TAP_HOLD: Duration = Duration::from_millis(120);
const KEY_GAP: Duration = Duration::from_millis(150);

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Output image format for `GET /phones/<id>/screen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShotFormat {
    Png,
    Ppm,
}

impl ShotFormat {
    pub(crate) fn parse(query: Option<&str>) -> Result<Self, String> {
        match query {
            None | Some("" | "png") => Ok(Self::Png),
            Some("ppm") => Ok(Self::Ppm),
            Some(other) => Err(format!("format must be png or ppm, got {other:?}")),
        }
    }
}

/// One screenshot with its MIME type, source (`qmp` or `vphoned`), and pixel dimensions.
#[derive(Debug)]
pub(crate) struct Shot {
    pub(crate) content_type: &'static str,
    pub(crate) bytes: Vec<u8>,
    pub(crate) source: &'static str,
    pub(crate) size: (u32, u32),
}

/// Reads `<phone_dir>/gfx-res` (`WxH`, as `tools/set-scale.sh` and `run-vphone.sh` use),
/// falling back to `1290x2796`.
pub(crate) fn resolution(phone_dir: &Path) -> (u32, u32) {
    let parsed = fs::read_to_string(phone_dir.join("gfx-res"))
        .ok()
        .and_then(|s| {
            let (w, h) = s.trim().split_once('x')?;
            let w: u32 = w.parse().ok()?;
            let h: u32 = h.parse().ok()?;
            (w > 0 && h > 0).then_some((w, h))
        });
    parsed.unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT))
}

/// Parses a binary P6 PPM image (`width`, `height`, exact `width * height * 3` RGB bytes).
fn parse_ppm(raw: &[u8]) -> Result<(u32, u32, &[u8]), String> {
    if !raw.starts_with(b"P6") || !raw.get(2).is_some_and(u8::is_ascii_whitespace) {
        return Err("not a binary P6 PPM".to_owned());
    }
    let mut i = 3;
    let mut nums = [0u32; 3];
    for slot in &mut nums {
        loop {
            while i < raw.len() && raw[i].is_ascii_whitespace() {
                i += 1;
            }
            if raw.get(i) == Some(&b'#') {
                while i < raw.len() && raw[i] != b'\n' {
                    i += 1;
                }
            } else {
                break;
            }
        }
        let start = i;
        while i < raw.len() && raw[i].is_ascii_digit() {
            i += 1;
        }
        if start == i {
            return Err("truncated PPM header".to_owned());
        }
        let token = std::str::from_utf8(&raw[start..i]).map_err(|e| e.to_string())?;
        *slot = token
            .parse::<u32>()
            .map_err(|_| format!("invalid PPM header value {token:?}"))?;
    }
    let [width, height, maxval] = nums;
    if width == 0 || height == 0 {
        return Err(format!("invalid PPM dimensions {width}x{height}"));
    }
    if maxval != 255 {
        return Err(format!("unsupported PPM maxval {maxval} (expected 255)"));
    }
    // Netpbm P6: exactly one whitespace byte separates maxval from raw RGB pixels.
    if !raw.get(i).is_some_and(u8::is_ascii_whitespace) {
        return Err("missing separator after PPM maxval".to_owned());
    }
    let pixels = &raw[i + 1..];
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(3))
        .ok_or("PPM dimensions overflow")?;
    if pixels.len() < expected {
        return Err(format!(
            "truncated PPM pixels: got {} bytes, expected {expected}",
            pixels.len()
        ));
    }
    Ok((width, height, &pixels[..expected]))
}

fn push_png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) -> Result<(), String> {
    let len = u32::try_from(data.len()).map_err(|_| "PNG chunk exceeds 4 GiB")?;
    let mut crc = Crc::new();
    crc.update(&kind);
    crc.update(data);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
    Ok(())
}

/// Encodes 8-bit RGB pixels into a standard PNG on the caller's thread (outside QEMU's BQL).
fn encode_png_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or("PNG row width overflow")?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    let mut filtered = Vec::with_capacity(row_bytes + 1);
    for row in rgb.chunks_exact(row_bytes) {
        filtered.clear();
        // PNG Sub filter (1): turns flat UI fills into runs of zeros before DEFLATE.
        filtered.push(1);
        for (x, &b) in row.iter().enumerate() {
            let left = if x >= 3 { row[x - 3] } else { 0 };
            filtered.push(b.wrapping_sub(left));
        }
        encoder
            .write_all(&filtered)
            .map_err(|e| format!("PNG compress: {e}"))?;
    }
    let idat = encoder.finish().map_err(|e| format!("PNG compress: {e}"))?;
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // truecolor RGB
    let mut out = Vec::with_capacity(PNG_MAGIC.len() + 25 + 12 + idat.len() + 12);
    out.extend_from_slice(PNG_MAGIC);
    push_png_chunk(&mut out, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut out, *b"IDAT", &idat)?;
    push_png_chunk(&mut out, *b"IEND", &[])?;
    Ok(out)
}

/// Extracts `(width, height)` from a PNG's IHDR chunk, if present and valid.
fn png_size(raw: &[u8]) -> Option<(u32, u32)> {
    if raw.len() < 24 || !raw.starts_with(PNG_MAGIC) || &raw[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(raw[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(raw[20..24].try_into().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Captures one screenshot from QMP (`screendump` as PPM, encoded to PNG off-BQL unless `Ppm`
/// was asked), falling back to vphoned's `screen.screenshot`.
pub(crate) fn shot(fleet: &Mutex<Fleet>, id: &str, format: ShotFormat) -> Result<Shot, Refused> {
    static N: AtomicU64 = AtomicU64::new(0);
    let (run, phone_dir, running) = {
        let f = lock(fleet);
        (f.paths.run(id), f.paths.phone(id), f.status(id).is_some())
    };
    if !running {
        return Err((
            409,
            format!("phone {id} is not running: POST /phones/{id}/start"),
        ));
    }
    let fallback_size = resolution(&phone_dir);
    // QEMU writes raw PPM under BQL (milliseconds) instead of stalling all vCPUs on PNG
    // compression; PNG encoding runs on this HTTP thread after screendump returns.
    let file = run.join(format!("screen-{}.ppm", N.fetch_add(1, Ordering::Relaxed)));
    let dumped = Qmp::connect(&run.join("qmp.sock")).and_then(|mut q| {
        q.execute(
            "screendump",
            Some(&json!({ "filename": file, "format": "ppm" })),
        )
    });
    let raw = dumped
        .and_then(|_| fs::read(&file).map_err(|e| format!("reading {}: {e}", file.display())));
    let _ = fs::remove_file(&file);
    let qmp_error = match raw {
        Ok(bytes) if bytes.starts_with(b"P6") => match parse_ppm(&bytes) {
            Ok((w, h, rgb)) => match format {
                ShotFormat::Ppm => {
                    return Ok(Shot {
                        content_type: "image/x-portable-pixmap",
                        bytes,
                        source: "qmp",
                        size: (w, h),
                    });
                }
                ShotFormat::Png => match encode_png_rgb(w, h, rgb) {
                    Ok(png) => {
                        return Ok(Shot {
                            content_type: "image/png",
                            bytes: png,
                            source: "qmp",
                            size: (w, h),
                        });
                    }
                    Err(e) => e,
                },
            },
            Err(e) => e,
        },
        // Backwards compatibility if a QMP endpoint returns PNG directly.
        Ok(png) if png.starts_with(PNG_MAGIC) => {
            let size = png_size(&png).unwrap_or(fallback_size);
            return Ok(Shot {
                content_type: "image/png",
                bytes: png,
                source: "qmp",
                size,
            });
        }
        Ok(_) => "screendump wrote neither PPM nor PNG".to_owned(),
        Err(e) => e,
    };
    // No display (GFX=0) or no QMP: ask the guest.
    let upstream = wake_for_use(fleet, id)?;
    let rpc = r#"{"method":"screen.screenshot","params":{}}"#;
    let fail = |e: &str| {
        (
            502,
            format!("no screen: QMP: {qmp_error}; vphoned screen.screenshot: {e}"),
        )
    };
    let (code, text) = host::vphoned(&upstream, "POST", "/v1/rpc", rpc, Some(host::CALL_TIMEOUT))
        .map_err(|e| fail(&e))?;
    let answer: Value = serde_json::from_str(&text).map_err(|_| fail(&format!("{code} {text}")))?;
    let result = answer["result"]
        .as_object()
        .ok_or_else(|| fail(&format!("{code} {text}")))?;
    // shortcut: the image is the longest string in the result; its key name is IcliKit's.
    let image = result
        .values()
        .filter_map(Value::as_str)
        .max_by_key(|s| s.len())
        .and_then(|s| BASE64.decode(s.trim()).ok())
        .ok_or_else(|| fail("no base64 image in the result"))?;
    let jpeg = result.get("mime_type").and_then(Value::as_str) != Some("image/png");
    let size = match (
        result
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        result
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
    ) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => png_size(&image).unwrap_or(fallback_size),
    };
    Ok(Shot {
        content_type: if jpeg { "image/jpeg" } else { "image/png" },
        bytes: image,
        source: "vphoned",
        size,
    })
}

/// A character's QEMU key code, and whether it needs shift (a US layout).
fn qcode(c: char) -> Option<(bool, String)> {
    const PLAIN: [(char, &str); 13] = [
        (' ', "spc"),
        ('\n', "ret"),
        ('\t', "tab"),
        ('-', "minus"),
        ('=', "equal"),
        (',', "comma"),
        ('.', "dot"),
        ('/', "slash"),
        (';', "semicolon"),
        ('\'', "apostrophe"),
        ('[', "bracket_left"),
        (']', "bracket_right"),
        ('\\', "backslash"),
    ];
    const SHIFTED: &str = "!@#$%^&*()_+<>?:\"{}|~";
    const UNSHIFTED: &str = "1234567890-=,./;'[]\\`";
    match c {
        'a'..='z' | '0'..='9' => Some((false, c.to_string())),
        'A'..='Z' => Some((true, c.to_ascii_lowercase().to_string())),
        '`' => Some((false, "grave_accent".to_owned())),
        _ => {
            if let Some((_, q)) = PLAIN.iter().find(|(p, _)| *p == c) {
                return Some((false, (*q).to_owned()));
            }
            let i = SHIFTED.chars().position(|s| s == c)?;
            qcode(UNSHIFTED.chars().nth(i)?).map(|(_, q)| (true, q))
        }
    }
}

fn point(body: &Value, x: &str, y: &str, (w, h): (u32, u32)) -> Result<Value, String> {
    let (width, height) = (f64::from(w), f64::from(h));
    let (Some(px), Some(py)) = (body[x].as_f64(), body[y].as_f64()) else {
        return Err(format!(
            "needs numbers {x} and {y}: screen pixels, 0-{w} by 0-{h}"
        ));
    };
    if !(0.0..=width).contains(&px) || !(0.0..=height).contains(&py) {
        return Err(format!("{x},{y} = {px},{py} is off the {w}x{h} screen"));
    }
    let axis = |v: f64, max: f64| (v / max * AXIS_MAX).round();
    Ok(json!({ "events": [
        { "type": "abs", "data": { "axis": "x", "value": axis(px, width) } },
        { "type": "abs", "data": { "axis": "y", "value": axis(py, height) } },
    ] }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Press {
    Down,
    Up,
}

fn button(name: &str, press: Press) -> Value {
    json!({ "events": [{ "type": "btn", "data": { "down": press == Press::Down, "button": name } }] })
}

/// The QMP commands for one input action, each with the pause after it.
fn plan(body: &Value, size: (u32, u32)) -> Result<Vec<(&'static str, Value, Duration)>, String> {
    let none = Duration::ZERO;
    let ev = "input-send-event";
    match body["action"].as_str() {
        Some("tap") => Ok(vec![
            (ev, point(body, "x", "y", size)?, BEFORE_PRESS),
            (ev, button("left", Press::Down), TAP_HOLD),
            (ev, button("left", Press::Up), none),
        ]),
        Some("swipe") => {
            let start = point(body, "x0", "y0", size)?;
            point(body, "x1", "y1", size)?;
            let ms = body["ms"].as_u64().unwrap_or(300);
            let steps: u16 = body["steps"].as_u64().map_or(20, |n| u16::try_from(n.clamp(1, 1000)).unwrap_or(20));
            let mut out = vec![(ev, start, BEFORE_PRESS), (ev, button("left", Press::Down), none)];
            let f = |k: &str| body[k].as_f64().unwrap_or(0.0);
            for i in 1..=steps {
                let t = f64::from(i) / f64::from(steps);
                let at = json!({ "x": f("x0") + (f("x1") - f("x0")) * t, "y": f("y0") + (f("y1") - f("y0")) * t });
                out.push((ev, point(&at, "x", "y", size)?, Duration::from_millis(ms / u64::from(steps))));
            }
            out.push((ev, button("left", Press::Up), none));
            Ok(out)
        }
        // A middle click: usb-touchscreen turns it into Cmd+H, iOS's Home shortcut.
        Some("home") => Ok(vec![(ev, button("middle", Press::Down), Duration::from_millis(100)), (ev, button("middle", Press::Up), none)]),
        Some("key") => body["keys"]
            .as_array()
            .filter(|k| !k.is_empty())
            .ok_or("key needs keys: [\"ret\", ...] (QEMU qcodes)")?
            .iter()
            .map(|k| {
                let k = k.as_str().ok_or("each key is a QEMU qcode string")?;
                Ok(("send-key", json!({ "keys": [{ "type": "qcode", "data": k }] }), KEY_GAP))
            })
            .collect(),
        Some("text") => body["text"]
            .as_str()
            .ok_or("text needs text: \"...\"")?
            .chars()
            .map(|c| {
                let (shift, q) = qcode(c).ok_or_else(|| {
                    format!("{c:?} has no US key: send it with vphoned input.type (POST /phones/<id>/v1/rpc)")
                })?;
                let mut keys = vec![json!({ "type": "qcode", "data": q })];
                if shift {
                    keys.insert(0, json!({ "type": "qcode", "data": "shift" }));
                }
                Ok(("send-key", json!({ "keys": keys }), KEY_GAP))
            })
            .collect(),
        _ => Err("body: {\"action\": \"tap\"|\"swipe\"|\"key\"|\"text\"|\"home\", ...} (docs/AUTOMATION.md)".to_owned()),
    }
}

/// `POST /phones/<id>/input`: wakes a parked phone, then sends the action's QMP commands.
pub(crate) fn input(fleet: &Mutex<Fleet>, id: &str, body: &str) -> Refused {
    let refuse = |code: u16, e: &str| (code, json!({ "error": e }).to_string());
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return refuse(
            400,
            "body must be JSON: {\"action\": \"tap\", \"x\": 645, \"y\": 1398}",
        );
    };
    let phone_dir = lock(fleet).paths.phone(id);
    let size = resolution(&phone_dir);
    let commands = match plan(&body, size) {
        Ok(c) => c,
        Err(e) => return refuse(400, &e),
    };
    if let Err((code, e)) = wake_for_use(fleet, id) {
        return refuse(code, &e);
    }
    let socket = lock(fleet).paths.run(id).join("qmp.sock");
    let mut qmp = match Qmp::connect(&socket) {
        Ok(q) => q,
        Err(e) => return refuse(502, &e),
    };
    let mut sent = Vec::new();
    for (command, args, pause) in commands {
        if let Err(e) = qmp.execute(command, Some(&args)) {
            return refuse(502, &e);
        }
        sent.push(json!({ "execute": command, "arguments": args }));
        thread::sleep(pause);
    }
    (
        200,
        json!({ "ok": true, "phone": id, "qmp": sent }).to_string(),
    )
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use flate2::read::ZlibDecoder;

    use super::*;
    use crate::tests::TempDir;

    const DEFAULT_SIZE: (u32, u32) = (DEFAULT_WIDTH, DEFAULT_HEIGHT);

    #[test]
    fn text_maps_to_us_keys() {
        assert_eq!(qcode('a'), Some((false, "a".to_owned())));
        assert_eq!(qcode('Q'), Some((true, "q".to_owned())));
        assert_eq!(qcode('!'), Some((true, "1".to_owned())));
        assert_eq!(qcode('~'), Some((true, "grave_accent".to_owned())));
        assert_eq!(qcode('?'), Some((true, "slash".to_owned())));
        assert_eq!(qcode('é'), None);
        assert!(plan(&json!({"action": "text", "text": "é"}), DEFAULT_SIZE).is_err());
    }

    #[test]
    fn taps_are_scaled_to_the_axis_and_checked() {
        let p = plan(&json!({"action": "tap", "x": 1290, "y": 0}), DEFAULT_SIZE).unwrap();
        assert_eq!(p[0].1["events"][0]["data"]["value"], 32767.0);
        assert_eq!(p[0].1["events"][1]["data"]["value"], 0.0);
        assert!(plan(&json!({"action": "tap", "x": 2000, "y": 5}), DEFAULT_SIZE).is_err());
        let swipe = plan(
            &json!({"action": "swipe", "x0": 0, "y0": 0, "x1": 10, "y1": 10, "steps": 4}),
            DEFAULT_SIZE,
        );
        assert_eq!(swipe.unwrap().len(), 7);
    }

    #[test]
    fn custom_gfx_res_scales_and_bounds_taps() {
        let dir = TempDir::new("vphone-gfx-res");
        assert_eq!(resolution(&dir), DEFAULT_SIZE);
        fs::write(dir.join("gfx-res"), "448x932\n").unwrap();
        let size = resolution(&dir);
        assert_eq!(size, (448, 932));
        let p = plan(&json!({"action": "tap", "x": 224, "y": 466}), size).unwrap();
        assert_eq!(p[0].1["events"][0]["data"]["value"], 16384.0);
        assert_eq!(p[0].1["events"][1]["data"]["value"], 16384.0);
        assert!(plan(&json!({"action": "tap", "x": 500, "y": 100}), size).is_err());
        // Malformed gfx-res falls back cleanly.
        fs::write(dir.join("gfx-res"), "0x932\n").unwrap();
        assert_eq!(resolution(&dir), DEFAULT_SIZE);
        fs::write(dir.join("gfx-res"), "bogus").unwrap();
        assert_eq!(resolution(&dir), DEFAULT_SIZE);
    }

    #[test]
    fn ppm_to_png_round_trips_pixels_and_checks_chunks() {
        let pixels: Vec<u8> = (0..24u8).map(|i| i.wrapping_mul(11)).collect();
        let mut ppm = b"P6\n# QEMU screendump comment\n4 2\n255\n".to_vec();
        ppm.extend_from_slice(&pixels);
        let (w, h, rgb) = parse_ppm(&ppm).unwrap();
        assert_eq!((w, h, rgb), (4, 2, pixels.as_slice()));
        let png = encode_png_rgb(w, h, rgb).unwrap();
        assert_eq!(png_size(&png), Some((4, 2)));
        // Verify every chunk CRC and decode IDAT back to the exact RGB pixels.
        let mut pos = PNG_MAGIC.len();
        let mut idat = Vec::new();
        while pos < png.len() {
            let len =
                usize::try_from(u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap())).unwrap();
            let kind = &png[pos + 4..pos + 8];
            let data = &png[pos + 8..pos + 8 + len];
            let stored_crc =
                u32::from_be_bytes(png[pos + 8 + len..pos + 12 + len].try_into().unwrap());
            let mut crc = Crc::new();
            crc.update(kind);
            crc.update(data);
            assert_eq!(crc.sum(), stored_crc, "CRC mismatch on {kind:?}");
            if kind == b"IDAT" {
                idat.extend_from_slice(data);
            }
            pos += 12 + len;
        }
        let mut raw_rows = Vec::new();
        ZlibDecoder::new(idat.as_slice())
            .read_to_end(&mut raw_rows)
            .unwrap();
        let row_bytes = usize::try_from(w).unwrap() * 3;
        let mut decoded = Vec::new();
        for row in raw_rows.chunks_exact(row_bytes + 1) {
            assert_eq!(row[0], 1, "Sub filter");
            let mut prev = vec![0u8; row_bytes];
            for (x, &v) in row[1..].iter().enumerate() {
                let left = if x >= 3 { prev[x - 3] } else { 0 };
                prev[x] = v.wrapping_add(left);
            }
            decoded.extend_from_slice(&prev);
        }
        assert_eq!(decoded, pixels);
    }

    #[test]
    fn ppm_rejects_malformed_and_truncated_inputs() {
        // Leading whitespace pixel byte (0x20) after the single separator is preserved!
        let single_px = b"P6\n1 1\n255\n \n\t";
        assert_eq!(parse_ppm(single_px).unwrap(), (1, 1, &b" \n\t"[..]));
        for bad in [
            &b"P3\n1 1\n255\n0 0 0"[..],
            &b"P6\n0 1\n255\n"[..],
            &b"P6\n1 1\n65535\n\x00\x00\x00"[..],
            &b"P6\n2 2\n255\n\x01\x02"[..],
        ] {
            assert!(parse_ppm(bad).is_err(), "accepted {bad:?}");
        }
        assert_eq!(ShotFormat::parse(None), Ok(ShotFormat::Png));
        assert_eq!(ShotFormat::parse(Some("ppm")), Ok(ShotFormat::Ppm));
        assert!(ShotFormat::parse(Some("bmp")).is_err());
    }
}
