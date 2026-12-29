//! 单文件直链下载并核对：流式写到调用方给的临时路径，边下边算
//! SHA-256，字节数与哈希都对上才返回 `Ok`；超量、短缺、哈希不符、
//! 取消都报错且不留半成品。语音模型这类不在清单仓库里的文件用它，
//! 多个地址依次试（官方源在前、镜像在后），哈希核对保证镜像
//! 也换不了内容。装到正式位置（改名）由调用方做，失败不碰旧文件。

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::DownloadError;
use crate::http::client;

/// 进度最多这么久报一次，免得每个数据块都重画界面。
const REPORT_EVERY: Duration = Duration::from_millis(100);

/// 从 `urls` 依次下载一个文件到 `part_path`，核对字节数与 SHA-256。
/// `progress(done, total)` 报已下字节；`cancelled` 置位后在数据块
/// 之间停下。成功时 `part_path` 是完整且核对过的文件，调用方改名
/// 安装；失败时半成品已删。
pub fn download_verified(
    urls: &[String],
    part_path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    cancelled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
) -> Result<(), DownloadError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| DownloadError::CantStart(error.to_string()))?;
    let client = client()?;
    let mut last_error = DownloadError::Unreachable;
    for url in urls {
        if cancelled.load(Ordering::SeqCst) {
            let _ = std::fs::remove_file(part_path);
            return Err(DownloadError::Cancelled);
        }
        match runtime.block_on(fetch_one(
            &client,
            url,
            part_path,
            expected_bytes,
            expected_sha256,
            cancelled,
            progress,
        )) {
            Ok(()) => return Ok(()),
            Err(DownloadError::Cancelled) => {
                let _ = std::fs::remove_file(part_path);
                return Err(DownloadError::Cancelled);
            }
            Err(error) => {
                tracing::warn!(url, error = %error, "verified download failed, trying next url");
                last_error = error;
            }
        }
    }
    let _ = std::fs::remove_file(part_path);
    Err(last_error)
}

async fn fetch_one(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    cancelled: &AtomicBool,
    progress: &dyn Fn(u64, u64),
) -> Result<(), DownloadError> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(describe)?;
    if let Some(length) = response.content_length()
        && length != expected_bytes
    {
        return Err(DownloadError::TooLarge);
    }
    let mut file =
        File::create(part_path).map_err(|error| DownloadError::CantWrite(error.to_string()))?;
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    let mut reported = Instant::now();
    progress(0, expected_bytes);
    while let Some(chunk) = response.chunk().await.map_err(describe)? {
        if cancelled.load(Ordering::SeqCst) {
            return Err(DownloadError::Cancelled);
        }
        done = done.saturating_add(chunk.len() as u64);
        if done > expected_bytes {
            return Err(DownloadError::TooLarge);
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .map_err(|error| DownloadError::CantWrite(error.to_string()))?;
        if reported.elapsed() >= REPORT_EVERY {
            reported = Instant::now();
            progress(done, expected_bytes);
        }
    }
    file.flush()
        .map_err(|error| DownloadError::CantWrite(error.to_string()))?;
    drop(file);
    if done != expected_bytes {
        return Err(DownloadError::Network(format!(
            "short download: {done} of {expected_bytes} bytes"
        )));
    }
    let actual = hex(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256.trim()) {
        return Err(DownloadError::BadChecksum {
            name: part_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
    }
    progress(done, expected_bytes);
    Ok(())
}

/// 现有文件是不是已经是期望的那一份（大小 + SHA-256）：手动装好的
/// 模型不重下，坏文件 / 半成品返回假、走重新下载。
pub fn file_matches(path: &Path, expected_bytes: u64, expected_sha256: &str) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() != expected_bytes {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return false,
        }
    }
    hex(&hasher.finalize()).eq_ignore_ascii_case(expected_sha256.trim())
}

fn describe(error: reqwest::Error) -> DownloadError {
    tracing::debug!(?error, "verified download request failed");
    if error.is_timeout() {
        DownloadError::Timeout
    } else if let Some(status) = error.status() {
        DownloadError::Status(status.as_u16())
    } else if error.is_connect() {
        DownloadError::Unreachable
    } else {
        DownloadError::Network(error.to_string())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_matches_checks_size_and_hash() {
        let dir = std::env::temp_dir().join("qingjian-verified-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tokens.txt");
        std::fs::write(&path, b"abc").unwrap();
        let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(file_matches(&path, 3, sha));
        assert!(!file_matches(&path, 4, sha));
        assert!(!file_matches(&path, 3, "00"));
        assert!(!file_matches(&dir.join("missing"), 3, sha));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancelled_download_leaves_no_part_file() {
        let dir = std::env::temp_dir().join("qingjian-verified-cancel-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("model.part");
        std::fs::write(&part, b"half").unwrap();
        let cancelled = AtomicBool::new(true);
        let result = download_verified(
            &["https://example.invalid/model".to_owned()],
            &part,
            3,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            &cancelled,
            &|_, _| {},
        );
        assert_eq!(result, Err(DownloadError::Cancelled));
        assert!(!part.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    /// 本地 HTTP 服务器发固定字节：真实传输走完整
    /// `download_verified`（连接、流式写、边下边算哈希），
    /// 不是只测取消 / 哈希纯函数。模型下载的真实源是
    /// HTTPS 大文件，CI 不下 240 MB，这条守传输层本身。
    #[test]
    fn real_http_download_verifies_and_installs_part_file() {
        use std::io::{Read as _, Write as _};
        let body: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let sha = hex(&Sha256::digest(&body));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_body = body.clone();
        let server = std::thread::spawn(move || {
            // 两趟请求：哈希对的一趟、哈希错的一趟。
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    server_body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&server_body).unwrap();
                stream.flush().unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!(
            "qingjian-verified-http-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("model.part");
        let cancelled = AtomicBool::new(false);
        let url = format!("http://{addr}/model.int8.onnx");
        download_verified(
            std::slice::from_ref(&url),
            &part,
            body.len() as u64,
            &sha,
            &cancelled,
            &|_, _| {},
        )
        .expect("real http download with matching hash");
        assert_eq!(std::fs::read(&part).unwrap(), body);
        assert!(file_matches(&part, body.len() as u64, &sha));

        // 哈希对不上：报错且半成品不留，旧文件不被冒充。
        let bad = dir.join("bad.part");
        let result = download_verified(
            &[url],
            &bad,
            body.len() as u64,
            "00",
            &cancelled,
            &|_, _| {},
        );
        assert!(matches!(result, Err(DownloadError::BadChecksum { .. })));
        assert!(!bad.exists());
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
