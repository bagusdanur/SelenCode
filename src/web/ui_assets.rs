//! Bundel Web UI SvelteKit + PWA (Lunar Slate, header mobile 3 zona, modal `/model` + Provider,
//! Shiki syntax highlighting, Inspector Trace/Raw Log, ikon PNG anti-aliased) yang dikompres gzip
//! dan ditanam langsung di dalam binary `selen` (`assets/webui-spa.bin`, ~321 KB).

use flate2::read::GzDecoder;
use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;

static SPA_GZIP_BLOB: &[u8] = include_bytes!("../../assets/webui-spa.bin");

fn unpack_embedded_spa() -> HashMap<String, Vec<u8>> {
    let mut map = HashMap::new();
    let mut decoder = GzDecoder::new(SPA_GZIP_BLOB);
    let mut raw = Vec::new();
    if decoder.read_to_end(&mut raw).is_err() {
        return map;
    }
    let mut pos = 0usize;
    while pos + 4 <= raw.len() {
        let path_len = u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        pos += 4;
        if pos + path_len + 4 > raw.len() {
            break;
        }
        let path = String::from_utf8_lossy(&raw[pos..pos + path_len]).to_string();
        pos += path_len;
        let data_len = u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        pos += 4;
        if pos + data_len > raw.len() {
            break;
        }
        let data = raw[pos..pos + data_len].to_vec();
        pos += data_len;
        map.insert(path, data);
    }
    map
}

fn spa_map() -> &'static HashMap<String, Vec<u8>> {
    static MAP: OnceLock<HashMap<String, Vec<u8>>> = OnceLock::new();
    MAP.get_or_init(unpack_embedded_spa)
}

/// Cari aset statis SvelteKit SPA berdasarkan path (mis. `"/index.html"`, `"/_app/immutable/..."`,
/// `"/manifest.webmanifest"`, `"/sw.js"`, `"/icons/icon-192.png"`).
pub fn lookup_embedded(path: &str) -> Option<&'static [u8]> {
    let key = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    spa_map().get(&key).map(|v| v.as_slice())
}

/// Jumlah total berkas aset SPA yang berhasil tertanam di binary.
pub fn embedded_file_count() -> usize {
    spa_map().len()
}

/// Daftar seluruh path berkas aset SPA yang tertanam di binary.
pub fn embedded_paths() -> Vec<String> {
    spa_map().keys().cloned().collect()
}

pub const FALLBACK_INDEX_HTML: &str = "<!doctype html><html><head><title>Selen Agent</title></head><body><h1>Selen Agent</h1></body></html>";
