//! Safe remote multimodal image inlining (SSRF defense, DNS-pinned fetch,
//! redirect hop validation, size cap, and lossless 24/32-bit BMP -> PNG normalization).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use base64::Engine as _;
use futures_util::StreamExt;
use serde_json::{json, Value};
use url::Url;

use crate::storage::{LogLevel, StorageService};

pub const DEFAULT_MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BMP_PIXELS: usize = 40_000_000;
const MAX_REDIRECT_HOPS: usize = 5;

const BLOCKED_IMAGE_HOSTS: &[&str] = &[
    "localhost",
    "localhost.localdomain",
    "ip6-localhost",
    "ip6-loopback",
    "metadata",
    "metadata.google.internal",
    "metadata.azure.internal",
];

/// Return `true` only if `ip` is globally routable (rejects loopback, RFC1918 private,
/// link-local, CGNAT `100.64.0.0/10`, multicast, reserved, unspecified, and IPv4-mapped non-public).
pub fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_public(v4),
        IpAddr::V6(v6) => ipv6_is_public(v6),
    }
}

fn ipv4_is_public(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    let is_cgnat = o[0] == 100 && (64..=127).contains(&o[1]);
    let is_benchmarking = o[0] == 198 && (o[1] == 18 || o[1] == 19);
    let is_ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
    let is_reserved_240 = o[0] >= 240;
    let is_this_network = o[0] == 0;
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || is_cgnat
        || is_benchmarking
        || is_ietf_protocol
        || is_reserved_240
        || is_this_network)
}

fn ipv6_is_public(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return ipv4_is_public(mapped);
    }
    let segs = v6.segments();
    let is_unique_local = (segs[0] & 0xfe00) == 0xfc00;
    let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
    let is_site_local = (segs[0] & 0xffc0) == 0xfec0;
    let is_documentation = segs[0] == 0x2001 && segs[1] == 0x0db8;
    let is_discard = segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0;
    let is_v4_compat = segs[0..6] == [0; 6] && (segs[6] != 0 || segs[7] > 1);
    if is_v4_compat {
        let compat = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return ipv4_is_public(compat);
    }
    !(v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || is_unique_local
        || is_link_local
        || is_site_local
        || is_documentation
        || is_discard)
}

fn strip_host_brackets(host: &str) -> String {
    let trimmed = host.trim().to_ascii_lowercase();
    trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&trimmed)
        .to_owned()
}

pub async fn resolve_public_connect_ip(host: &str, port: u16) -> Result<IpAddr, String> {
    let cleaned = strip_host_brackets(host);
    if cleaned.is_empty() {
        return Err("缺少主机名".to_owned());
    }
    if BLOCKED_IMAGE_HOSTS.contains(&cleaned.as_str()) || cleaned.ends_with(".localhost") {
        return Err(format!("禁止访问本机/元数据主机: {cleaned}"));
    }
    if let Ok(ip) = cleaned.parse::<IpAddr>() {
        if !ip_is_public(ip) {
            return Err(format!("禁止访问内网/保留地址: {ip}"));
        }
        return Ok(ip);
    }

    let addrs = tokio::net::lookup_host((cleaned.as_str(), port))
        .await
        .map_err(|_| format!("域名无法解析: {cleaned}"))?;
    let ips: Vec<IpAddr> = addrs.map(|sa| sa.ip()).collect();
    validate_resolved_ips(&cleaned, &ips)
}

pub fn validate_resolved_ips(host: &str, ips: &[IpAddr]) -> Result<IpAddr, String> {
    let cleaned = strip_host_brackets(host);
    if cleaned.is_empty() {
        return Err("缺少主机名".to_owned());
    }
    if BLOCKED_IMAGE_HOSTS.contains(&cleaned.as_str()) || cleaned.ends_with(".localhost") {
        return Err(format!("禁止访问本机/元数据主机: {cleaned}"));
    }
    if let Ok(ip) = cleaned.parse::<IpAddr>() {
        if !ip_is_public(ip) {
            return Err(format!("禁止访问内网/保留地址: {ip}"));
        }
        return Ok(ip);
    }
    if ips.is_empty() {
        return Err(format!("域名无法解析: {cleaned}"));
    }
    for &ip in ips {
        if !ip_is_public(ip) {
            return Err(format!("域名 {cleaned} 解析到内网/保留地址: {ip}"));
        }
    }
    Ok(ips[0])
}

pub async fn url_is_safe_for_fetch(raw_url: &str) -> Result<(), String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("URL 解析失败: {e}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("不支持的协议: {scheme}"));
    }
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    let host = parsed.host_str().unwrap_or("");
    let _ = resolve_public_connect_ip(host, port).await?;
    Ok(())
}

/// Losslessly encode a 24-bit or 32-bit uncompressed/bitfields BMP into PNG bytes.
pub fn bmp_to_png(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 54 || &data[..2] != b"BM" {
        return Err("not a BMP image".to_owned());
    }
    let offset = u32::from_le_bytes(data[10..14].try_into().unwrap()) as usize;
    let header_size = u32::from_le_bytes(data[14..18].try_into().unwrap()) as usize;
    let width = i32::from_le_bytes(data[18..22].try_into().unwrap());
    let raw_height = i32::from_le_bytes(data[22..26].try_into().unwrap());
    let planes = u16::from_le_bytes(data[26..28].try_into().unwrap());
    let bpp = u16::from_le_bytes(data[28..30].try_into().unwrap());
    let compression = if header_size >= 40 {
        u32::from_le_bytes(data[30..34].try_into().unwrap())
    } else {
        0
    };
    if planes != 1
        || width <= 0
        || raw_height == 0
        || (compression != 0 && compression != 3)
        || (bpp != 24 && bpp != 32)
    {
        return Err("unsupported BMP variant".to_owned());
    }

    let topdown = raw_height < 0;
    let height = raw_height.unsigned_abs() as usize;
    let width_u = width as usize;
    let total_pixels = width_u
        .checked_mul(height)
        .ok_or_else(|| "BMP dimensions overflow".to_owned())?;
    if total_pixels > MAX_BMP_PIXELS {
        return Err("BMP dimensions exceed safety pixel limit".to_owned());
    }

    let row_size = (bpp as usize * width_u).div_ceil(32) * 4;
    let needed = offset
        .checked_add(
            row_size
                .checked_mul(height)
                .ok_or_else(|| "BMP payload overflow".to_owned())?,
        )
        .ok_or_else(|| "BMP payload overflow".to_owned())?;
    if needed > data.len() {
        return Err("truncated BMP payload".to_owned());
    }

    let px_bytes = (bpp / 8) as usize;
    let mut pixels = Vec::with_capacity(width_u * height * px_bytes);
    let mut alpha_used = false;
    for y in 0..height {
        let src_y = if topdown { y } else { height - 1 - y };
        let base = offset + src_y * row_size;
        for x in 0..width_u {
            let pos = base + x * px_bytes;
            let b = data[pos];
            let g = data[pos + 1];
            let r = data[pos + 2];
            if bpp == 32 {
                let a = data[pos + 3];
                alpha_used = alpha_used || (a != 0);
                pixels.extend_from_slice(&[r, g, b, a]);
            } else {
                pixels.extend_from_slice(&[r, g, b]);
            }
        }
    }

    let (color_type, final_pixels) = if bpp == 32 && !alpha_used {
        let mut rgb = Vec::with_capacity(width_u * height * 3);
        for chunk in pixels.as_chunks::<4>().0 {
            rgb.extend_from_slice(&chunk[..3]);
        }
        (png::ColorType::Rgb, rgb)
    } else if bpp == 32 {
        (png::ColorType::Rgba, pixels)
    } else {
        (png::ColorType::Rgb, pixels)
    };

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width_u as u32, height as u32);
        encoder.set_color(color_type);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("PNG header error: {e}"))?;
        writer
            .write_image_data(&final_pixels)
            .map_err(|e| format!("PNG encode error: {e}"))?;
    }
    Ok(out)
}

/// Convert `data:image/bmp;base64,...` (or raw `"BM"` magic data URIs) to PNG data URIs.
pub fn normalize_image_data_uri(uri: &str) -> String {
    if !uri.starts_with("data:") {
        return uri.to_owned();
    }
    let Some(comma_idx) = uri.find(',') else {
        return uri.to_owned();
    };
    let meta = &uri[..comma_idx];
    if !meta.contains(";base64") {
        return uri.to_owned();
    }
    let payload = &uri[comma_idx + 1..];
    let mime = meta[5..]
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_bmp_mime = matches!(
        mime.as_str(),
        "image/bmp" | "image/x-ms-bmp" | "image/x-bmp"
    );
    if !is_bmp_mime
        && !matches!(
            mime.as_str(),
            "application/octet-stream" | "image/png" | "image/jpeg"
        )
    {
        return uri.to_owned();
    }

    let compact: String = payload.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let Ok(raw) = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(compact.as_bytes()))
    else {
        return uri.to_owned();
    };
    if !is_bmp_mime && !raw.starts_with(b"BM") {
        return uri.to_owned();
    }
    match bmp_to_png(&raw) {
        Ok(png_bytes) => {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
            format!("data:image/png;base64,{b64}")
        }
        Err(_) => uri.to_owned(),
    }
}

fn infer_mime_from_url(raw_url: &str) -> &'static str {
    let low = raw_url
        .split('?')
        .next()
        .unwrap_or(raw_url)
        .to_ascii_lowercase();
    for (ext, m) in [
        (".png", "image/png"),
        (".jpg", "image/jpeg"),
        (".jpeg", "image/jpeg"),
        (".webp", "image/webp"),
        (".gif", "image/gif"),
        (".bmp", "image/bmp"),
    ] {
        if low.ends_with(ext) {
            return m;
        }
    }
    "image/png"
}

pub async fn url_to_data_uri(
    raw_url: &str,
    timeout: Duration,
    max_image_bytes: usize,
    user_agent: &str,
    storage: Option<&StorageService>,
) -> String {
    if raw_url.is_empty() || raw_url.starts_with("data:") {
        return raw_url.to_owned();
    }
    if !raw_url.starts_with("http://") && !raw_url.starts_with("https://") {
        return raw_url.to_owned();
    }
    if max_image_bytes == 0 {
        if let Some(st) = storage {
            st.write_log(
                LogLevel::Info,
                &format!(
                    "⚠️ 远程图片下载已禁用 (WORKBUDDY2API_MAX_IMAGE_MB=0)，跳过: {}",
                    raw_url.chars().take(60).collect::<String>()
                ),
            );
        }
        return raw_url.to_owned();
    }

    let mut mime = infer_mime_from_url(raw_url).to_owned();
    let mut current = raw_url.to_owned();

    for _ in 0..MAX_REDIRECT_HOPS {
        let Ok(parsed) = Url::parse(&current) else {
            return raw_url.to_owned();
        };
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return raw_url.to_owned();
        }
        let Some(orig_host) = parsed.host_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return raw_url.to_owned();
        };
        let port = parsed
            .port_or_known_default()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });

        let connect_ip = match resolve_public_connect_ip(orig_host, port).await {
            Ok(ip) => ip,
            Err(reason) => {
                if let Some(st) = storage {
                    st.write_log(
                        LogLevel::Info,
                        &format!(
                            "🚫 远程图片拒绝下载（{reason}）: {}",
                            current.chars().take(60).collect::<String>()
                        ),
                    );
                }
                return raw_url.to_owned();
            }
        };

        let host_clean = strip_host_brackets(orig_host);
        let Ok(client) = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve(&host_clean, SocketAddr::new(connect_ip, port))
            .build()
        else {
            return raw_url.to_owned();
        };

        let resp = match client
            .get(&current)
            .header(reqwest::header::USER_AGENT, user_agent)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return raw_url.to_owned(),
        };

        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return raw_url.to_owned();
            };
            let Ok(next_url) = parsed.join(loc) else {
                return raw_url.to_owned();
            };
            current = next_url.to_string();
            continue;
        }
        if status != 200 {
            return raw_url.to_owned();
        }

        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if ct.starts_with("image/") {
            mime = ct.clone();
        }
        if let Some(cl) = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
        {
            if cl > max_image_bytes {
                return raw_url.to_owned();
            }
        }

        let mut buf = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let Ok(chunk) = chunk_res else {
                return raw_url.to_owned();
            };
            if buf.len().saturating_add(chunk.len()) > max_image_bytes {
                return raw_url.to_owned();
            }
            buf.extend_from_slice(&chunk);
        }

        if buf.is_empty() || !ct.starts_with("image/") {
            return raw_url.to_owned();
        }

        if matches!(
            mime.as_str(),
            "image/bmp" | "image/x-ms-bmp" | "image/x-bmp"
        ) || buf.starts_with(b"BM")
        {
            if let Ok(png_bytes) = bmp_to_png(&buf) {
                buf = png_bytes;
                mime = "image/png".to_owned();
            }
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
        return format!("data:{mime};base64,{b64}");
    }

    raw_url.to_owned()
}

/// Inline `image_url` HTTP(S) images into data URIs and normalize BMP data URIs to PNG.
pub async fn inline_remote_images(
    messages: &mut Value,
    max_image_bytes: usize,
    user_agent: &str,
    storage: Option<&StorageService>,
) {
    let Some(msgs) = messages.as_array_mut() else {
        return;
    };

    let mut urls: Vec<(usize, usize, String)> = Vec::new();
    for (mi, msg) in msgs.iter_mut().enumerate() {
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for (pi, part) in parts.iter_mut().enumerate() {
            let Some(p_obj) = part.as_object_mut() else {
                continue;
            };
            if p_obj.get("type").and_then(Value::as_str) != Some("image_url") {
                continue;
            }
            match p_obj.get_mut("image_url") {
                Some(Value::Object(iu)) => {
                    if let Some(u) = iu.get("url").and_then(Value::as_str) {
                        if u.starts_with("http://") || u.starts_with("https://") {
                            urls.push((mi, pi, u.to_owned()));
                        } else {
                            let norm = normalize_image_data_uri(u);
                            iu.insert("url".to_owned(), Value::String(norm));
                        }
                    }
                }
                Some(Value::String(u)) => {
                    let s = u.clone();
                    if s.starts_with("http://") || s.starts_with("https://") {
                        urls.push((mi, pi, s));
                    } else {
                        let norm = normalize_image_data_uri(&s);
                        p_obj.insert("image_url".to_owned(), json!({ "url": norm }));
                    }
                }
                _ => {}
            }
        }
    }

    if urls.is_empty() {
        return;
    }

    let futs = urls.iter().map(|(_, _, u)| {
        url_to_data_uri(
            u,
            Duration::from_secs(15),
            max_image_bytes,
            user_agent,
            storage,
        )
    });
    let resolved = futures_util::future::join_all(futs).await;

    for ((mi, pi, _), data_uri) in urls.into_iter().zip(resolved) {
        let norm = normalize_image_data_uri(&data_uri);
        if let Some(p_obj) = msgs
            .get_mut(mi)
            .and_then(|m| m.get_mut("content"))
            .and_then(Value::as_array_mut)
            .and_then(|ps| ps.get_mut(pi))
            .and_then(Value::as_object_mut)
        {
            match p_obj.get_mut("image_url") {
                Some(Value::Object(iu)) => {
                    iu.insert("url".to_owned(), Value::String(norm));
                }
                _ => {
                    p_obj.insert("image_url".to_owned(), json!({ "url": norm }));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn ssrf_rejects_private_loopback_cgnat_link_local_metadata_and_mapped_v6() {
        let blocked = [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fe80::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:100.64.1.2",
        ];
        for s in blocked {
            let ip: IpAddr = s.parse().unwrap();
            assert!(!ip_is_public(ip), "must reject {s}");
        }

        let public = ["1.1.1.1", "8.8.8.8", "93.184.216.34", "2606:4700:4700::1111"];
        for s in public {
            let ip: IpAddr = s.parse().unwrap();
            assert!(ip_is_public(ip), "must allow {s}");
        }

        assert!(validate_resolved_ips(
            "metadata.google.internal",
            &["8.8.8.8".parse().unwrap()]
        )
        .is_err());
        assert!(validate_resolved_ips("api.localhost", &["8.8.8.8".parse().unwrap()]).is_err());
        assert!(validate_resolved_ips(
            "evil.example.com",
            &["8.8.8.8".parse().unwrap(), "10.0.0.1".parse().unwrap()],
        )
        .is_err());
    }

    #[tokio::test]
    async fn url_to_data_uri_blocks_loopback_without_making_connection() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let app = Router::new().route(
            "/secret.png",
            get(move || {
                let h = Arc::clone(&hits_clone);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "secret"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let target = format!("http://127.0.0.1:{}/secret.png", addr.port());
        let out = url_to_data_uri(
            &target,
            Duration::from_secs(2),
            DEFAULT_MAX_IMAGE_BYTES,
            "test-agent",
            None,
        )
        .await;
        assert_eq!(out, target);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        handle.abort();
    }

    #[test]
    fn bmp_to_png_and_data_uri_normalize_24_and_32_bit_images() {
        let mut bmp = vec![0u8; 54 + 8];
        let bmp_len = (bmp.len() as u32).to_le_bytes();
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&bmp_len);
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&2i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1i32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&24u16.to_le_bytes());
        bmp[54..60].copy_from_slice(&[0, 0, 255, 255, 0, 0]);

        let png_bytes = bmp_to_png(&bmp).unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        // 32-bit top-down BMP with non-zero alpha
        let mut bmp32 = vec![0u8; 54 + 4];
        let bmp32_len = (bmp32.len() as u32).to_le_bytes();
        bmp32[0..2].copy_from_slice(b"BM");
        bmp32[2..6].copy_from_slice(&bmp32_len);
        bmp32[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp32[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp32[18..22].copy_from_slice(&1i32.to_le_bytes());
        bmp32[22..26].copy_from_slice(&(-1i32).to_le_bytes());
        bmp32[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp32[28..30].copy_from_slice(&32u16.to_le_bytes());
        bmp32[54..58].copy_from_slice(&[10, 20, 30, 128]);
        assert!(bmp_to_png(&bmp32).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));

        let bmp_uri = format!(
            "data:image/bmp;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bmp)
        );
        let normalized = normalize_image_data_uri(&bmp_uri);
        assert!(normalized.starts_with("data:image/png;base64,"));
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(normalized.split(',').nth(1).unwrap())
            .unwrap();
        assert!(decoded.starts_with(b"\x89PNG\r\n\x1a\n"));

        assert_eq!(normalize_image_data_uri(&normalized), normalized);
    }

    #[tokio::test]
    async fn inline_remote_images_normalizes_bmp_data_uris_and_string_image_url() {
        let mut bmp = vec![0u8; 54 + 4];
        let bmp_len = (bmp.len() as u32).to_le_bytes();
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&bmp_len);
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&1i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1i32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&24u16.to_le_bytes());
        bmp[54..57].copy_from_slice(&[10, 20, 30]);

        let bmp_uri = format!(
            "data:image/bmp;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bmp)
        );
        let mut msgs = json!([
            {
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": bmp_uri }
                ]
            }
        ]);
        inline_remote_images(&mut msgs, DEFAULT_MAX_IMAGE_BYTES, "ua", None).await;
        let out_url = msgs[0]["content"][0]["image_url"]["url"].as_str().unwrap();
        assert!(out_url.starts_with("data:image/png;base64,"));
    }
}
