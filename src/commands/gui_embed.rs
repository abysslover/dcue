//! Headless Lico Embedded Tab Protocol v1 (`--embed`) backend for `dcue`.
//!
//! Renders the shared `gui::ui` 3-pane interface directly into an XRGB32 pixel buffer
//! (`0xFFRRGGBB` u32 LE) and exchanges binary frames / NDJSON input events over `stdin`/`stdout`
//! with zero external crate dependencies, zero OS windows, and zero idle CPU when unfocused.

use super::ui::{self, DrawSurface, GuiKey, HitBox, ThemePalette, UiEffect};
use super::{FlatRow, GuiState};
use crate::registry::RuntimeContext;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::io::{self, BufRead, BufWriter, Write};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub const LCEM_MAGIC: [u8; 4] = *b"LCEM";
pub const LCEM_VERSION: u8 = 1;
pub const KIND_RAW_FRAME: u8 = 1;
pub const KIND_RLE_FRAME: u8 = 2;
pub const KIND_JSON_EVENT: u8 = 3;
pub const MAX_JSON_EVENT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct EmbedOptions {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub theme: String,
}

impl Default for EmbedOptions {
    fn default() -> Self {
        Self {
            width: 1200,
            height: 800,
            scale: 1.0,
            theme: "dark".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostMsg {
    Resize {
        w: u32,
        h: u32,
        #[serde(default)]
        scale: Option<f64>,
    },
    Theme {
        mode: String,
        #[serde(default)]
        bg: Option<u32>,
        #[serde(default)]
        fg: Option<u32>,
        #[serde(default)]
        accent: Option<u32>,
    },
    MouseMove {
        x: f64,
        y: f64,
    },
    MouseDown {
        x: f64,
        y: f64,
        #[serde(default = "default_left_button")]
        button: String,
    },
    MouseUp {
        x: f64,
        y: f64,
        #[serde(default = "default_left_button")]
        button: String,
    },
    Wheel {
        #[serde(default)]
        x: f64,
        #[serde(default)]
        y: f64,
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
    },
    Key {
        key: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        alt: bool,
    },
    Focus {
        focused: bool,
    },
    Close,
}

fn default_left_button() -> String {
    "left".to_string()
}

pub const MAX_EMBED_DIM: u32 = 4096;

pub fn clamp_dims(w: u32, h: u32) -> (u32, u32) {
    (w.clamp(1, MAX_EMBED_DIM), h.clamp(1, MAX_EMBED_DIM))
}

pub fn clamp_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.25, 4.0)
    } else {
        1.0
    }
}

pub fn logical_dims(phys_w: u32, phys_h: u32, scale: f64) -> (i32, i32) {
    let s = clamp_scale(scale);
    let lw = ((phys_w as f64) / s).round().max(1.0) as i32;
    let lh = ((phys_h as f64) / s).round().max(1.0) as i32;
    (lw, lh)
}

fn write_packet_header<W: Write>(out: &mut W, kind: u8, payload_len: u32) -> io::Result<()> {
    let mut hdr = [0u8; 12];
    hdr[0..4].copy_from_slice(&LCEM_MAGIC);
    hdr[4] = LCEM_VERSION;
    hdr[5] = kind;
    hdr[6..8].copy_from_slice(&0u16.to_le_bytes());
    hdr[8..12].copy_from_slice(&payload_len.to_le_bytes());
    out.write_all(&hdr)
}

/// Encodes an XRGB32 (`0xFFRRGGBB`) pixel buffer into RLE payload (`w, h, [count, pixel]...`).
pub fn encode_rle_payload(w: u32, h: u32, pixels: &[u32], out_buf: &mut Vec<u8>) {
    out_buf.clear();
    out_buf.extend_from_slice(&w.to_le_bytes());
    out_buf.extend_from_slice(&h.to_le_bytes());
    let mut iter = pixels.iter().copied();
    let Some(first) = iter.next() else {
        return;
    };
    let mut cur = first | 0xff00_0000;
    let mut run: u32 = 1;
    for raw in iter {
        let px = raw | 0xff00_0000;
        if px == cur && run < u32::MAX {
            run += 1;
        } else {
            out_buf.extend_from_slice(&run.to_le_bytes());
            out_buf.extend_from_slice(&cur.to_le_bytes());
            cur = px;
            run = 1;
        }
    }
    out_buf.extend_from_slice(&run.to_le_bytes());
    out_buf.extend_from_slice(&cur.to_le_bytes());
}

/// Decodes a `KIND_RLE_FRAME` payload (`w, h, [count, pixel]...`) back into `Vec<u32>`.
pub fn decode_rle_payload(payload: &[u8]) -> Result<(u32, u32, Vec<u32>)> {
    if payload.len() < 8 {
        bail!("RLE payload too short: {} bytes", payload.len());
    }
    let w = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    let h = u32::from_le_bytes(payload[4..8].try_into().unwrap());
    let expected = (w as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| anyhow::anyhow!("frame dimensions overflow"))?;
    let runs = &payload[8..];
    if !runs.len().is_multiple_of(8) {
        bail!("RLE payload runs length {} not multiple of 8", runs.len());
    }
    let mut pixels = Vec::with_capacity(expected);
    for chunk in runs.chunks_exact(8) {
        let count = u32::from_le_bytes(chunk[0..4].try_into().unwrap()) as usize;
        let px = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
        if pixels.len().saturating_add(count) > expected {
            bail!("RLE pixel count exceeds frame size {}", expected);
        }
        pixels.resize(pixels.len() + count, px);
    }
    if pixels.len() != expected {
        bail!(
            "RLE decoded {} pixels, expected {} ({}x{})",
            pixels.len(),
            expected,
            w,
            h
        );
    }
    Ok((w, h, pixels))
}

/// Writes an XRGB32 frame packet using RLE (`kind=2`) when smaller than Raw (`kind=1`), else Raw.
pub fn write_frame_auto<W: Write>(
    out: &mut W,
    w: u32,
    h: u32,
    pixels: &[u32],
    rle_scratch: &mut Vec<u8>,
) -> io::Result<u8> {
    let raw_payload_len = 8usize + pixels.len() * 4;
    encode_rle_payload(w, h, pixels, rle_scratch);
    if rle_scratch.len() < raw_payload_len && rle_scratch.len() <= u32::MAX as usize {
        write_packet_header(out, KIND_RLE_FRAME, rle_scratch.len() as u32)?;
        out.write_all(rle_scratch)?;
        out.flush()?;
        return Ok(KIND_RLE_FRAME);
    }
    write_packet_header(out, KIND_RAW_FRAME, raw_payload_len as u32)?;
    out.write_all(&w.to_le_bytes())?;
    out.write_all(&h.to_le_bytes())?;
    for &raw in pixels {
        let px = raw | 0xff00_0000;
        out.write_all(&px.to_le_bytes())?;
    }
    out.flush()?;
    Ok(KIND_RAW_FRAME)
}

/// Writes a `kind=3` JSON control event packet (capped at 64 KiB).
pub fn write_json_event<W: Write>(out: &mut W, value: &serde_json::Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if bytes.len() > MAX_JSON_EVENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "JSON control event exceeds 64 KiB protocol limit",
        ));
    }
    write_packet_header(out, KIND_JSON_EVENT, bytes.len() as u32)?;
    out.write_all(&bytes)?;
    out.flush()
}

/// Minimal pure-Rust software pixel surface fallback (used when Cairo/Pango or Win32 DIB
/// is unavailable, and for deterministic headless rendering tests).
pub struct SoftwareSurface<'a> {
    pixels: &'a mut [u32],
    phys_w: i32,
    phys_h: i32,
    scale: f64,
}

impl<'a> SoftwareSurface<'a> {
    pub fn new(pixels: &'a mut [u32], phys_w: u32, phys_h: u32, scale: f64) -> Self {
        Self {
            pixels,
            phys_w: phys_w as i32,
            phys_h: phys_h as i32,
            scale: clamp_scale(scale),
        }
    }

    fn sx(&self, v: i32) -> i32 {
        ((v as f64) * self.scale).round() as i32
    }

    fn sdim(&self, v: i32) -> i32 {
        if v <= 0 {
            0
        } else {
            ((v as f64) * self.scale).round().max(1.0) as i32
        }
    }

    #[inline]
    fn put_px(&mut self, x: i32, y: i32, xrgb: u32) {
        if x >= 0 && y >= 0 && x < self.phys_w && y < self.phys_h {
            let idx = (y as usize) * (self.phys_w as usize) + (x as usize);
            if idx < self.pixels.len() {
                self.pixels[idx] = xrgb;
            }
        }
    }

    fn fill_phys(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.phys_w);
        let y1 = (y + h).min(self.phys_h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let xrgb = 0xff00_0000 | (rgb & 0x00ff_ffff);
        let pw = self.phys_w as usize;
        for row in y0..y1 {
            let base = (row as usize) * pw;
            self.pixels[base + (x0 as usize)..base + (x1 as usize)].fill(xrgb);
        }
    }

    fn draw_glyph_5x7(&mut self, px: i32, py: i32, ch: char, xrgb: u32, bold: bool, cell: i32) {
        let rows = glyph_5x7(ch);
        let c = cell.max(1);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits >> (4 - rx)) & 1 != 0 {
                    let gx = px + rx * c;
                    let gy = py + (ry as i32) * c;
                    self.fill_phys(gx, gy, c, c, xrgb);
                    if bold {
                        self.fill_phys(gx + 1, gy, c, c, xrgb);
                    }
                }
            }
        }
    }
}

impl<'a> DrawSurface for SoftwareSurface<'a> {
    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        let px = self.sx(x);
        let py = self.sx(y);
        let pw = self.sdim(w);
        let ph = self.sdim(h);
        self.fill_phys(px, py, pw, ph, rgb);
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        let px = self.sx(x);
        let py = self.sx(y);
        let pw = self.sdim(w);
        let ph = self.sdim(h);
        let t = self.sdim(1);
        if pw <= 0 || ph <= 0 {
            return;
        }
        self.fill_phys(px, py, pw, t, rgb);
        self.fill_phys(px, py + ph - t, pw, t, rgb);
        self.fill_phys(px, py, t, ph, rgb);
        self.fill_phys(px + pw - t, py, t, ph, rgb);
    }

    fn line(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, rgb: u32) {
        let mut x0 = self.sx(x1);
        let mut y0 = self.sx(y1);
        let x1p = self.sx(x2);
        let y1p = self.sx(y2);
        let dx = (x1p - x0).abs();
        let sx = if x0 < x1p { 1 } else { -1 };
        let dy = -(y1p - y0).abs();
        let sy = if y0 < y1p { 1 } else { -1 };
        let mut err = dx + dy;
        let xrgb = 0xff00_0000 | (rgb & 0x00ff_ffff);
        loop {
            self.put_px(x0, y0, xrgb);
            if x0 == x1p && y0 == y1p {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    fn text(&mut self, x: i32, y: i32, s: &str, rgb: u32, bold: bool, max_px: i32) {
        if max_px <= 0 || s.is_empty() {
            return;
        }
        let max_chars = (max_px / 8).max(1) as usize;
        let clean: Vec<char> = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let display: Vec<char> = if clean.len() > max_chars {
            if max_chars > 3 {
                let mut v = clean[..max_chars - 3].to_vec();
                v.extend(['.', '.', '.']);
                v
            } else {
                clean[..max_chars].to_vec()
            }
        } else {
            clean
        };
        let cell = (self.scale.round() as i32).max(1);
        let advance = self.sdim(8);
        let start_x = self.sx(x);
        let start_y = self.sx(y - 10);
        let xrgb = 0xff00_0000 | (rgb & 0x00ff_ffff);
        for (i, ch) in display.into_iter().enumerate() {
            self.draw_glyph_5x7(start_x + (i as i32) * advance, start_y, ch, xrgb, bold, cell);
        }
    }

    fn char_w(&self) -> i32 {
        8
    }
}

/// Compact 5x7 bitmap font for printable ASCII (fallback when system vector fonts are absent).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0a, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0a, 0x1f, 0x0a, 0x0a, 0x1f, 0x0a, 0x00],
        '$' => [0x04, 0x0f, 0x14, 0x0e, 0x05, 0x1e, 0x04],
        '%' => [0x19, 0x1a, 0x04, 0x04, 0x0b, 0x13, 0x00],
        '&' => [0x0c, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0d],
        '\'' => [0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x0a, 0x04, 0x1f, 0x04, 0x0a, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1f, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04],
        '/' => [0x01, 0x02, 0x04, 0x04, 0x08, 0x10, 0x00],
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1f],
        '3' => [0x1e, 0x01, 0x01, 0x0e, 0x01, 0x01, 0x1e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x0e, 0x10, 0x1e, 0x11, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x01, 0x0e],
        ':' => [0x00, 0x00, 0x04, 0x00, 0x00, 0x04, 0x00],
        ';' => [0x00, 0x00, 0x04, 0x00, 0x00, 0x04, 0x08],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1f, 0x00, 0x1f, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0e, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        '@' => [0x0e, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0e],
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1e],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x0a, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1b, 0x11],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        '[' => [0x0e, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0e],
        '\\' => [0x10, 0x08, 0x04, 0x04, 0x02, 0x01, 0x00],
        ']' => [0x0e, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0e],
        '^' => [0x04, 0x0a, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1f],
        '`' => [0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x0e, 0x01, 0x0f, 0x11, 0x0f],
        'b' => [0x10, 0x10, 0x1e, 0x11, 0x11, 0x11, 0x1e],
        'c' => [0x00, 0x00, 0x0e, 0x10, 0x10, 0x11, 0x0e],
        'd' => [0x01, 0x01, 0x0f, 0x11, 0x11, 0x11, 0x0f],
        'e' => [0x00, 0x00, 0x0e, 0x11, 0x1f, 0x10, 0x0e],
        'f' => [0x06, 0x08, 0x1e, 0x08, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x0f, 0x11, 0x11, 0x0f, 0x01, 0x0e],
        'h' => [0x10, 0x10, 0x1e, 0x11, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0c, 0x04, 0x04, 0x04, 0x0e],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0c],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0c, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'm' => [0x00, 0x00, 0x1a, 0x15, 0x15, 0x15, 0x11],
        'n' => [0x00, 0x00, 0x1e, 0x11, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0e, 0x11, 0x11, 0x11, 0x0e],
        'p' => [0x00, 0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10],
        'q' => [0x00, 0x0f, 0x11, 0x11, 0x0f, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0f, 0x10, 0x0e, 0x01, 0x1e],
        't' => [0x08, 0x08, 0x1e, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0d],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0a],
        'x' => [0x00, 0x00, 0x11, 0x0a, 0x04, 0x0a, 0x11],
        'y' => [0x00, 0x11, 0x11, 0x0f, 0x01, 0x11, 0x0e],
        'z' => [0x00, 0x00, 0x1f, 0x02, 0x04, 0x08, 0x1f],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        _ => [0x1f, 0x11, 0x15, 0x15, 0x11, 0x1f, 0x00],
    }
}

/// Renders a frame via the pure-Rust `SoftwareSurface` and returns the hit boxes.
pub(super) fn render_software_frame_with_hits(
    st: &GuiState,
    phys_w: u32,
    phys_h: u32,
    scale: f64,
    pixels: &mut Vec<u32>,
) -> Vec<HitBox> {
    let (pw, ph) = clamp_dims(phys_w, phys_h);
    let s = clamp_scale(scale);
    let (lw, lh) = logical_dims(pw, ph, s);
    pixels.resize((pw as usize) * (ph as usize), 0xff00_0000 | st.theme.bg);
    let mut surf = SoftwareSurface::new(pixels, pw, ph, s);
    let mut canvas = ui::Canvas::new(&mut surf);
    ui::render_frame(&mut canvas, st, lw, lh);
    canvas.hits
}

/// Renders a frame via the pure-Rust `SoftwareSurface` and returns the number of hit boxes.
pub fn render_software_frame(
    st: &GuiState,
    phys_w: u32,
    phys_h: u32,
    scale: f64,
    pixels: &mut Vec<u32>,
) -> usize {
    render_software_frame_with_hits(st, phys_w, phys_h, scale, pixels).len()
}

#[cfg(unix)]
mod cairo_img {
    use super::*;
    use std::ffi::{c_char, c_int, c_void};

    const RTLD_LAZY: c_int = 1;
    const CAIRO_FORMAT_RGB24: c_int = 1;
    const PANGO_SCALE: c_int = 1024;
    const PANGO_ELLIPSIZE_END: c_int = 3;

    type CairoSurface = c_void;
    type CairoCtx = c_void;
    type PangoLayout = c_void;
    type PangoFontDesc = c_void;

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    type FnImageSurfaceCreateForData = unsafe extern "C" fn(
        *mut u8,
        c_int,
        c_int,
        c_int,
        c_int,
    ) -> *mut CairoSurface;
    type FnSurfaceDestroy = unsafe extern "C" fn(*mut CairoSurface);
    type FnSurfaceFlush = unsafe extern "C" fn(*mut CairoSurface);
    type FnCreate = unsafe extern "C" fn(*mut CairoSurface) -> *mut CairoCtx;
    type FnDestroy = unsafe extern "C" fn(*mut CairoCtx);
    type FnScale = unsafe extern "C" fn(*mut CairoCtx, f64, f64);
    type FnSetSourceRgb = unsafe extern "C" fn(*mut CairoCtx, f64, f64, f64);
    type FnSetLineWidth = unsafe extern "C" fn(*mut CairoCtx, f64);
    type FnRectangle = unsafe extern "C" fn(*mut CairoCtx, f64, f64, f64, f64);
    type FnFill = unsafe extern "C" fn(*mut CairoCtx);
    type FnStroke = unsafe extern "C" fn(*mut CairoCtx);
    type FnMoveTo = unsafe extern "C" fn(*mut CairoCtx, f64, f64);
    type FnLineTo = unsafe extern "C" fn(*mut CairoCtx, f64, f64);
    type FnSave = unsafe extern "C" fn(*mut CairoCtx);
    type FnRestore = unsafe extern "C" fn(*mut CairoCtx);
    type FnClip = unsafe extern "C" fn(*mut CairoCtx);
    type FnCreateLayout = unsafe extern "C" fn(*mut CairoCtx) -> *mut PangoLayout;
    type FnShowLayout = unsafe extern "C" fn(*mut CairoCtx, *mut PangoLayout);
    type FnFontDescFromString = unsafe extern "C" fn(*const c_char) -> *mut PangoFontDesc;
    type FnFontDescFree = unsafe extern "C" fn(*mut PangoFontDesc);
    type FnLayoutSetFontDesc = unsafe extern "C" fn(*mut PangoLayout, *const PangoFontDesc);
    type FnLayoutSetText = unsafe extern "C" fn(*mut PangoLayout, *const c_char, c_int);
    type FnLayoutSetWidth = unsafe extern "C" fn(*mut PangoLayout, c_int);
    type FnLayoutSetEllipsize = unsafe extern "C" fn(*mut PangoLayout, c_int);
    type FnGObjectUnref = unsafe extern "C" fn(*mut c_void);

    unsafe fn sym<T: Copy>(handle: *mut c_void, name: &[u8]) -> Option<T> {
        let p = dlsym(handle, name.as_ptr() as *const c_char);
        if p.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy(&p))
        }
    }

    pub(super) struct CairoImageBackend {
        cairo_h: *mut c_void,
        pango_h: *mut c_void,
        pangocairo_h: *mut c_void,
        gobject_h: *mut c_void,
        font_reg: *mut PangoFontDesc,
        font_bold: *mut PangoFontDesc,
        image_surface_create_for_data: FnImageSurfaceCreateForData,
        surface_destroy: FnSurfaceDestroy,
        surface_flush: FnSurfaceFlush,
        create: FnCreate,
        destroy: FnDestroy,
        scale: FnScale,
        set_source_rgb: FnSetSourceRgb,
        set_line_width: FnSetLineWidth,
        rectangle: FnRectangle,
        fill: FnFill,
        stroke: FnStroke,
        move_to: FnMoveTo,
        line_to: FnLineTo,
        save: FnSave,
        restore: FnRestore,
        clip: FnClip,
        create_layout: FnCreateLayout,
        show_layout: FnShowLayout,
        font_desc_free: FnFontDescFree,
        layout_set_font_desc: FnLayoutSetFontDesc,
        layout_set_text: FnLayoutSetText,
        layout_set_width: FnLayoutSetWidth,
        layout_set_ellipsize: FnLayoutSetEllipsize,
        g_object_unref: FnGObjectUnref,
    }

    impl Drop for CairoImageBackend {
        fn drop(&mut self) {
            unsafe {
                if !self.font_reg.is_null() {
                    (self.font_desc_free)(self.font_reg);
                }
                if !self.font_bold.is_null() {
                    (self.font_desc_free)(self.font_bold);
                }
                if !self.pangocairo_h.is_null() {
                    let _ = dlclose(self.pangocairo_h);
                }
                if !self.pango_h.is_null() {
                    let _ = dlclose(self.pango_h);
                }
                if !self.cairo_h.is_null() {
                    let _ = dlclose(self.cairo_h);
                }
                if !self.gobject_h.is_null() {
                    let _ = dlclose(self.gobject_h);
                }
            }
        }
    }

    impl CairoImageBackend {
        pub(super) fn open() -> Option<Self> {
            unsafe {
                let cairo_h = dlopen(c"libcairo.so.2".as_ptr(), RTLD_LAZY);
                let pango_h = dlopen(c"libpango-1.0.so.0".as_ptr(), RTLD_LAZY);
                let pangocairo_h = dlopen(c"libpangocairo-1.0.so.0".as_ptr(), RTLD_LAZY);
                let gobject_h = dlopen(c"libgobject-2.0.so.0".as_ptr(), RTLD_LAZY);
                if cairo_h.is_null()
                    || pango_h.is_null()
                    || pangocairo_h.is_null()
                    || gobject_h.is_null()
                {
                    if !pangocairo_h.is_null() {
                        let _ = dlclose(pangocairo_h);
                    }
                    if !pango_h.is_null() {
                        let _ = dlclose(pango_h);
                    }
                    if !cairo_h.is_null() {
                        let _ = dlclose(cairo_h);
                    }
                    if !gobject_h.is_null() {
                        let _ = dlclose(gobject_h);
                    }
                    return None;
                }
                let font_desc_from_string: FnFontDescFromString =
                    sym(pango_h, b"pango_font_description_from_string\0")?;
                let font_desc_free: FnFontDescFree =
                    sym(pango_h, b"pango_font_description_free\0")?;
                let font_reg = font_desc_from_string(c"Monospace 9.5".as_ptr());
                let font_bold = font_desc_from_string(c"Monospace Bold 9.5".as_ptr());
                Some(Self {
                    cairo_h,
                    pango_h,
                    pangocairo_h,
                    gobject_h,
                    font_reg,
                    font_bold,
                    image_surface_create_for_data: sym(
                        cairo_h,
                        b"cairo_image_surface_create_for_data\0",
                    )?,
                    surface_destroy: sym(cairo_h, b"cairo_surface_destroy\0")?,
                    surface_flush: sym(cairo_h, b"cairo_surface_flush\0")?,
                    create: sym(cairo_h, b"cairo_create\0")?,
                    destroy: sym(cairo_h, b"cairo_destroy\0")?,
                    scale: sym(cairo_h, b"cairo_scale\0")?,
                    set_source_rgb: sym(cairo_h, b"cairo_set_source_rgb\0")?,
                    set_line_width: sym(cairo_h, b"cairo_set_line_width\0")?,
                    rectangle: sym(cairo_h, b"cairo_rectangle\0")?,
                    fill: sym(cairo_h, b"cairo_fill\0")?,
                    stroke: sym(cairo_h, b"cairo_stroke\0")?,
                    move_to: sym(cairo_h, b"cairo_move_to\0")?,
                    line_to: sym(cairo_h, b"cairo_line_to\0")?,
                    save: sym(cairo_h, b"cairo_save\0")?,
                    restore: sym(cairo_h, b"cairo_restore\0")?,
                    clip: sym(cairo_h, b"cairo_clip\0")?,
                    create_layout: sym(pangocairo_h, b"pango_cairo_create_layout\0")?,
                    show_layout: sym(pangocairo_h, b"pango_cairo_show_layout\0")?,
                    font_desc_free,
                    layout_set_font_desc: sym(
                        pango_h,
                        b"pango_layout_set_font_description\0",
                    )?,
                    layout_set_text: sym(pango_h, b"pango_layout_set_text\0")?,
                    layout_set_width: sym(pango_h, b"pango_layout_set_width\0")?,
                    layout_set_ellipsize: sym(pango_h, b"pango_layout_set_ellipsize\0")?,
                    g_object_unref: sym(gobject_h, b"g_object_unref\0")?,
                })
            }
        }

        pub(super) fn render(
            &self,
            st: &GuiState,
            phys_w: u32,
            phys_h: u32,
            scale: f64,
            pixels: &mut Vec<u32>,
        ) -> Option<Vec<HitBox>> {
            let (pw, ph) = clamp_dims(phys_w, phys_h);
            let s = clamp_scale(scale);
            let (lw, lh) = logical_dims(pw, ph, s);
            pixels.resize((pw as usize) * (ph as usize), 0xff00_0000 | st.theme.bg);
            let stride = (pw as c_int).checked_mul(4)?;
            unsafe {
                let surface = (self.image_surface_create_for_data)(
                    pixels.as_mut_ptr() as *mut u8,
                    CAIRO_FORMAT_RGB24,
                    pw as c_int,
                    ph as c_int,
                    stride,
                );
                if surface.is_null() {
                    return None;
                }
                let cr = (self.create)(surface);
                if cr.is_null() {
                    (self.surface_destroy)(surface);
                    return None;
                }
                (self.scale)(cr, s, s);
                let mut surf = CairoImgSurface { lib: self, cr };
                let mut canvas = ui::Canvas::new(&mut surf);
                ui::render_frame(&mut canvas, st, lw, lh);
                let hits = canvas.hits;
                (self.surface_flush)(surface);
                (self.destroy)(cr);
                (self.surface_destroy)(surface);
                for px in pixels.iter_mut() {
                    *px |= 0xff00_0000;
                }
                Some(hits)
            }
        }
    }

    fn rgb_f64(rgb: u32) -> (f64, f64, f64) {
        let r = ((rgb >> 16) & 0xff) as f64 / 255.0;
        let g = ((rgb >> 8) & 0xff) as f64 / 255.0;
        let b = (rgb & 0xff) as f64 / 255.0;
        (r, g, b)
    }

    struct CairoImgSurface<'a> {
        lib: &'a CairoImageBackend,
        cr: *mut CairoCtx,
    }

    impl<'a> DrawSurface for CairoImgSurface<'a> {
        fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
            if w <= 0 || h <= 0 {
                return;
            }
            let (r, g, b) = rgb_f64(rgb);
            unsafe {
                (self.lib.set_source_rgb)(self.cr, r, g, b);
                (self.lib.rectangle)(self.cr, x as f64, y as f64, w as f64, h as f64);
                (self.lib.fill)(self.cr);
            }
        }

        fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
            if w <= 1 || h <= 1 {
                return;
            }
            let (r, g, b) = rgb_f64(rgb);
            unsafe {
                (self.lib.set_source_rgb)(self.cr, r, g, b);
                (self.lib.set_line_width)(self.cr, 1.0);
                (self.lib.rectangle)(
                    self.cr,
                    x as f64 + 0.5,
                    y as f64 + 0.5,
                    (w - 1) as f64,
                    (h - 1) as f64,
                );
                (self.lib.stroke)(self.cr);
            }
        }

        fn line(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, rgb: u32) {
            let (r, g, b) = rgb_f64(rgb);
            unsafe {
                (self.lib.set_source_rgb)(self.cr, r, g, b);
                (self.lib.set_line_width)(self.cr, 1.2);
                (self.lib.move_to)(self.cr, x1 as f64 + 0.5, y1 as f64 + 0.5);
                (self.lib.line_to)(self.cr, x2 as f64 + 0.5, y2 as f64 + 0.5);
                (self.lib.stroke)(self.cr);
            }
        }

        fn text(&mut self, x: i32, y: i32, s: &str, rgb: u32, bold: bool, max_px: i32) {
            if max_px <= 0 || s.is_empty() {
                return;
            }
            let clean: String = s
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let (r, g, b) = rgb_f64(rgb);
            unsafe {
                let layout = (self.lib.create_layout)(self.cr);
                if layout.is_null() {
                    return;
                }
                let fd = if bold && !self.lib.font_bold.is_null() {
                    self.lib.font_bold
                } else {
                    self.lib.font_reg
                };
                if !fd.is_null() {
                    (self.lib.layout_set_font_desc)(layout, fd);
                }
                (self.lib.layout_set_width)(layout, max_px.saturating_mul(PANGO_SCALE));
                (self.lib.layout_set_ellipsize)(layout, PANGO_ELLIPSIZE_END);
                (self.lib.layout_set_text)(
                    layout,
                    clean.as_ptr() as *const c_char,
                    clean.len() as c_int,
                );
                (self.lib.save)(self.cr);
                (self.lib.rectangle)(self.cr, x as f64, (y - 14) as f64, max_px as f64, 20.0);
                (self.lib.clip)(self.cr);
                (self.lib.set_source_rgb)(self.cr, r, g, b);
                (self.lib.move_to)(self.cr, x as f64, (y - 13) as f64);
                (self.lib.show_layout)(self.cr, layout);
                (self.lib.restore)(self.cr);
                (self.lib.g_object_unref)(layout);
            }
        }

        fn char_w(&self) -> i32 {
            8
        }
    }
}

struct EmbedRenderer {
    #[cfg(unix)]
    cairo: Option<cairo_img::CairoImageBackend>,
}

impl EmbedRenderer {
    fn new() -> Self {
        Self {
            #[cfg(unix)]
            cairo: cairo_img::CairoImageBackend::open(),
        }
    }

    fn render(
        &self,
        st: &GuiState,
        phys_w: u32,
        phys_h: u32,
        scale: f64,
        pixels: &mut Vec<u32>,
    ) -> Vec<HitBox> {
        #[cfg(unix)]
        if let Some(ref c) = self.cairo {
            if let Some(hits) = c.render(st, phys_w, phys_h, scale, pixels) {
                return hits;
            }
        }
        #[cfg(windows)]
        if let Some(hits) = super::win32::render_offscreen_dib(st, phys_w, phys_h, scale, pixels) {
            return hits;
        }
        render_software_frame_with_hits(st, phys_w, phys_h, scale, pixels)
    }
}

enum StdinEvent {
    Line(String),
    Eof,
}

fn spawn_stdin_reader() -> mpsc::Receiver<StdinEvent> {
    let (tx, rx) = mpsc::channel::<StdinEvent>();
    let _ = thread::Builder::new()
        .name("dcue-embed-stdin".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = io::BufReader::new(stdin.lock());
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(StdinEvent::Eof);
                        break;
                    }
                    Ok(_) => {
                        if tx.send(StdinEvent::Line(line.clone())).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(StdinEvent::Eof);
                        break;
                    }
                }
            }
        });
    rx
}

fn folder_for_path(raw: &str) -> String {
    let p = Path::new(raw);
    if p.is_file() {
        p.parent()
            .map(|d| d.to_string_lossy().to_string())
            .unwrap_or_else(|| raw.to_string())
    } else {
        raw.to_string()
    }
}

fn path_for_hit(st: &GuiState, act: &ui::HitAction) -> Option<String> {
    match act {
        ui::HitAction::CopyPath(p) => Some(folder_for_path(p)),
        ui::HitAction::TreeRow { idx, .. } => match st.rows.get(*idx) {
            Some(FlatRow::Item { item_id, .. }) => st
                .item_by_id
                .get(item_id)
                .filter(|it| !it.primary_path.is_empty())
                .map(|it| folder_for_path(&it.primary_path)),
            Some(FlatRow::FsEntry { entry, .. }) => Some(folder_for_path(&entry.path)),
            _ => None,
        },
        _ => None,
    }
}

fn map_host_key(key: &str, text: &str) -> Option<GuiKey> {
    match key {
        "Escape" => Some(GuiKey::Escape),
        "Enter" | "Return" => Some(GuiKey::Return),
        "Backspace" => Some(GuiKey::Backspace),
        "Tab" => Some(GuiKey::Tab),
        "ArrowUp" | "Up" => Some(GuiKey::Up),
        "ArrowDown" | "Down" => Some(GuiKey::Down),
        "ArrowLeft" | "Left" => Some(GuiKey::Left),
        "ArrowRight" | "Right" => Some(GuiKey::Right),
        "PageUp" => Some(GuiKey::PageUp),
        "PageDown" => Some(GuiKey::PageDown),
        "Home" => Some(GuiKey::Home),
        "End" => Some(GuiKey::End),
        "Char" => text.chars().find(|c| !c.is_control()).map(GuiKey::Char),
        _ => {
            if !text.is_empty() {
                text.chars().find(|c| !c.is_control()).map(GuiKey::Char)
            } else {
                None
            }
        }
    }
}

struct EmbedViewport {
    phys_w: u32,
    phys_h: u32,
    scale: f64,
    focused: bool,
}

fn handle_host_msg<W: Write>(
    msg: HostMsg,
    st: &mut GuiState,
    hits: &[HitBox],
    vp: &mut EmbedViewport,
    out: &mut W,
) -> io::Result<(bool, bool)> {
    // Returns (should_exit, dirty)
    match msg {
        HostMsg::Resize {
            w,
            h,
            scale: new_scale,
        } => {
            let (nw, nh) = clamp_dims(w, h);
            let ns = new_scale.map(clamp_scale).unwrap_or(vp.scale);
            let changed = nw != vp.phys_w || nh != vp.phys_h || (ns - vp.scale).abs() > 1e-4;
            vp.phys_w = nw;
            vp.phys_h = nh;
            vp.scale = ns;
            Ok((false, changed))
        }
        HostMsg::Theme {
            mode,
            bg,
            fg,
            accent,
        } => {
            let next = ThemePalette::from_mode_and_hints(&mode, bg, fg, accent);
            let changed = next != st.theme;
            st.theme = next;
            Ok((false, changed))
        }
        HostMsg::MouseMove { .. } | HostMsg::MouseUp { .. } => Ok((false, false)),
        HostMsg::MouseDown { x, y, button } => {
            let s = clamp_scale(vp.scale);
            let lx = (x / s).round() as i32;
            let ly = (y / s).round() as i32;
            let btn = button.to_ascii_lowercase();
            if btn == "right" {
                for h in hits.iter().rev() {
                    if h.contains(lx, ly) {
                        if let Some(folder) = path_for_hit(st, &h.action) {
                            write_json_event(
                                out,
                                &serde_json::json!({ "ev": "open_folder", "path": folder }),
                            )?;
                            st.status_toast = Some(format!("Open folder: {}", folder));
                            return Ok((false, true));
                        }
                        break;
                    }
                }
                if let Some(p) = st.selected_path() {
                    let folder = folder_for_path(&p);
                    write_json_event(
                        out,
                        &serde_json::json!({ "ev": "open_folder", "path": folder }),
                    )?;
                    st.status_toast = Some(format!("Open folder: {}", folder));
                    return Ok((false, true));
                }
                return Ok((false, false));
            }
            if btn != "left" {
                return Ok((false, false));
            }
            let prev_host = st.active_host.clone();
            let prev_search = st.search_focused;
            st.search_focused = false;
            let mut action = None;
            for h in hits.iter().rev() {
                if h.contains(lx, ly) {
                    action = Some(h.action.clone());
                    break;
                }
            }
            if let Some(act) = action {
                let eff = ui::apply_hit_action_ex(st, act, false);
                if let UiEffect::Copy(text) = eff {
                    write_json_event(out, &serde_json::json!({ "ev": "copy", "text": text }))?;
                }
                if st.active_host != prev_host {
                    let title = format!("dcue [{}]", st.active_host);
                    write_json_event(out, &serde_json::json!({ "ev": "title", "text": title }))?;
                }
                return Ok((false, true));
            }
            Ok((false, prev_search != st.search_focused))
        }
        HostMsg::Wheel { dy, .. } => {
            if dy.abs() < 1e-6 || st.rows.is_empty() {
                return Ok((false, false));
            }
            let step = (dy.abs().round() as usize).max(1);
            let prev = st.scroll_row;
            if dy > 0.0 {
                // dy > 0: scroll up
                st.scroll_row = st.scroll_row.saturating_sub(step);
            } else {
                // dy < 0: scroll down
                let max_scroll = st.rows.len().saturating_sub(1);
                st.scroll_row = (st.scroll_row + step).min(max_scroll);
            }
            Ok((false, st.scroll_row != prev))
        }
        HostMsg::Key {
            key,
            text,
            ctrl,
            shift: _,
            alt,
        } => {
            if alt {
                return Ok((false, false));
            }
            if ctrl {
                let lower = text.to_ascii_lowercase();
                if lower == "c" || key.eq_ignore_ascii_case("c") {
                    if let Some(p) = st.selected_path() {
                        st.status_toast = Some(format!("Copied: {}", p));
                        write_json_event(out, &serde_json::json!({ "ev": "copy", "text": p }))?;
                        return Ok((false, true));
                    }
                    return Ok((false, false));
                }
                if lower == "f" || key.eq_ignore_ascii_case("f") {
                    st.search_focused = true;
                    return Ok((false, true));
                }
                if lower == "r" || key.eq_ignore_ascii_case("r") {
                    st.refresh();
                    return Ok((false, true));
                }
                if lower == "o" || key.eq_ignore_ascii_case("o") {
                    if let Some(p) = st.selected_path() {
                        let folder = folder_for_path(&p);
                        st.status_toast = Some(format!("Open folder: {}", folder));
                        write_json_event(
                            out,
                            &serde_json::json!({ "ev": "open_folder", "path": folder }),
                        )?;
                        return Ok((false, true));
                    }
                    return Ok((false, false));
                }
                return Ok((false, false));
            }
            let (_, lh) = logical_dims(vp.phys_w, vp.phys_h, vp.scale);
            let mut dirty = false;
            if key == "Char" && text.chars().count() > 1 && st.search_focused {
                for ch in text.chars() {
                    if !ch.is_control() {
                        let (_, d, _) = ui::apply_key_ex(st, GuiKey::Char(ch), lh, false);
                        dirty |= d;
                    }
                }
                return Ok((false, dirty));
            }
            if let Some(gkey) = map_host_key(&key, &text) {
                let (want_close, d, eff) = ui::apply_key_ex(st, gkey, lh, false);
                dirty |= d;
                if let UiEffect::Copy(copied) = eff {
                    write_json_event(out, &serde_json::json!({ "ev": "copy", "text": copied }))?;
                }
                if want_close {
                    // Request host tab close/park; keep running until host sends op=close or EOF.
                    write_json_event(out, &serde_json::json!({ "ev": "close" }))?;
                }
            }
            Ok((false, dirty))
        }
        HostMsg::Focus { focused: next } => {
            let became_focused = next && !vp.focused;
            vp.focused = next;
            if became_focused {
                let _ = st.poll_local_load();
                let _ = st.poll_ssh_scan();
                // Always emit a fresh frame on unfocused -> focused transition so Lico's
                // warm-standby unpark() (which clears its cached frame on park) receives a frame.
                Ok((false, true))
            } else {
                Ok((false, false))
            }
        }
        HostMsg::Close => Ok((true, false)),
    }
}

/// Runs `dcue` in Lico Embedded Tab Protocol v1 mode (`--embed`).
pub fn run_embed_gui(ctx: RuntimeContext, opts: EmbedOptions) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::with_capacity(256 * 1024, stdout.lock());

    // 1. Emit mandatory ready handshake immediately (<1ms) BEFORE catalog/doctor load so the
    //    host never trips its READY_TIMEOUT under cold cache or heavy disk I/O and falls back.
    write_json_event(
        &mut out,
        &serde_json::json!({
            "ev": "ready",
            "name": "dcue",
            "version": env!("CARGO_PKG_VERSION"),
        }),
    )?;

    let mut st = GuiState::new_fast(ctx)?;
    st.theme = ThemePalette::from_mode_and_hints(&opts.theme, None, None, None);

    let (phys_w, phys_h) = clamp_dims(opts.width, opts.height);
    let mut vp = EmbedViewport {
        phys_w,
        phys_h,
        scale: clamp_scale(opts.scale),
        focused: true,
    };

    let renderer = EmbedRenderer::new();
    let mut pixels: Vec<u32> = Vec::with_capacity((vp.phys_w as usize) * (vp.phys_h as usize));
    let mut rle_scratch: Vec<u8> = Vec::with_capacity(128 * 1024);

    // 2. Render & transmit initial cached-only frame immediately (never blocks on doctor/df/catalog build)
    let mut hits = renderer.render(&st, vp.phys_w, vp.phys_h, vp.scale, &mut pixels);
    if write_frame_auto(&mut out, vp.phys_w, vp.phys_h, &pixels, &mut rle_scratch).is_err() {
        return Ok(());
    }

    // 3. Kick off non-blocking local status/doctor/catalog load and SSH discovery in background
    st.start_local_load_async();
    st.start_ssh_scan_async(false);

    let rx = spawn_stdin_reader();
    let mut dirty = false;
    let mut ssh_dirty_pending = false;
    let mut last_paint = Instant::now();
    const SSH_COALESCE_INTERVAL: Duration = Duration::from_millis(350);

    loop {
        // When unfocused (parked) OR when no background work is active, block purely on stdin
        // so idle CPU and wakeups are strictly 0.
        let first_ev = if vp.focused && (st.background_loading() || ssh_dirty_pending) {
            match rx.recv_timeout(Duration::from_millis(80)) {
                Ok(ev) => Some(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(StdinEvent::Eof),
            }
        } else {
            match rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => Some(StdinEvent::Eof),
            }
        };

        let mut should_exit = false;
        let mut batch = Vec::new();
        if let Some(ev) = first_ev {
            batch.push(ev);
        }
        // Coalesce any already-buffered input events before repainting
        while let Ok(ev) = rx.try_recv() {
            batch.push(ev);
        }

        for ev in batch {
            match ev {
                StdinEvent::Eof => {
                    should_exit = true;
                    break;
                }
                StdinEvent::Line(line) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<HostMsg>(trimmed) {
                        Ok(msg) => {
                            match handle_host_msg(msg, &mut st, &hits, &mut vp, &mut out) {
                                Ok((exit_now, d)) => {
                                    dirty |= d;
                                    if exit_now {
                                        should_exit = true;
                                        break;
                                    }
                                }
                                Err(_) => {
                                    // Broken stdout pipe: host closed cleanly
                                    should_exit = true;
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("dcue --embed: ignoring invalid host message: {e}");
                        }
                    }
                }
            }
        }

        if should_exit {
            break;
        }

        if vp.focused {
            if st.poll_local_load() {
                dirty = true;
            }
            if st.poll_ssh_scan() {
                if !st.ssh_scanning {
                    dirty = true;
                } else {
                    ssh_dirty_pending = true;
                }
            }
            if ssh_dirty_pending && last_paint.elapsed() >= SSH_COALESCE_INTERVAL {
                dirty = true;
            }
        }

        if dirty && vp.focused {
            hits = renderer.render(&st, vp.phys_w, vp.phys_h, vp.scale, &mut pixels);
            if write_frame_auto(&mut out, vp.phys_w, vp.phys_h, &pixels, &mut rle_scratch).is_err()
            {
                break;
            }
            dirty = false;
            ssh_dirty_pending = false;
            last_paint = Instant::now();
        }
    }

    let _ = out.flush();
    Ok(())
}
