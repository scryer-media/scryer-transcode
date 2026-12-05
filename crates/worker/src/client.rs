//! Requests to the core over the one h2 connection.

use std::path::Path;
use std::sync::Arc;

use anyhow::bail;
use bytes::Bytes;
use scryer_transcode_link::api::{
    CRC_HEADER, KEEP_FROM_HEADER, MAX_JSON_BODY, MAX_READ, REASON_HEADER, Route, Target, UPLOAD_BLOCK, crc_header_value, parse_crc_header,
    parse_keep_from_header, parse_reason_header,
};
use scryer_transcode_link::body::{read_body, send_all};
use scryer_transcode_link::crc64;
use scryer_transcode_link::messages::UploadFinish;
use tokio::task::JoinSet;

use crate::cache::{BoxFuture, SourceRead};
use crate::fsx::read_exact_at;

/// Upload blocks in flight per file.
pub const UPLOADS_IN_FLIGHT: usize = 4;
/// Largest answer to a request that carries no data back.
const SMALL_ANSWER: usize = 4096;

#[derive(Clone)]
pub struct Link {
    send: h2::client::SendRequest<Bytes>,
}

pub struct Answer {
    pub status: u16,
    /// `x-keep-from` on a segment finish.
    pub keep_from: Option<u64>,
    /// `x-reason`, when it is a well-formed code.
    pub reason: Option<String>,
    pub crc: Option<u64>,
    pub body: Bytes,
}

impl Answer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn fail(&self, what: &str) -> anyhow::Error {
        anyhow::anyhow!("{what}: {} {}", self.status, self.reason.as_deref().unwrap_or("no reason"))
    }
}

impl Link {
    pub fn new(send: h2::client::SendRequest<Bytes>) -> Self {
        Self { send }
    }

    /// The h2 handle, for the long-lived control stream.
    pub fn sender(&self) -> h2::client::SendRequest<Bytes> {
        self.send.clone()
    }

    pub async fn call(&self, route: &Route, headers: &[(&str, String)], body: Bytes, max: usize) -> anyhow::Result<Answer> {
        let mut b = http::Request::builder().method(route.method()).uri(format!("https://core{}", route.path()));
        for (k, v) in headers {
            b = b.header(*k, v);
        }
        let req = b.body(())?;
        let mut send = self.send.clone().ready().await?;
        let (resp, mut tx) = send.send_request(req, body.is_empty())?;
        if !body.is_empty() {
            send_all(&mut tx, body, true).await?;
        }
        let resp = resp.await?;
        let status = resp.status().as_u16();
        let h = resp.headers();
        let reason = h.get(REASON_HEADER).and_then(|v| parse_reason_header(v.as_bytes())).map(str::to_string);
        let crc = h.get(CRC_HEADER).and_then(|v| parse_crc_header(v.as_bytes()));
        let keep_from = h.get(KEEP_FROM_HEADER).and_then(|v| parse_keep_from_header(v.as_bytes()));
        let mut body = resp.into_body();
        let body = read_body(&mut body, max).await?;
        Ok(Answer { status, keep_from, reason, crc, body })
    }

    /// POST raw bytes, expecting no data back.
    pub async fn post(&self, route: &Route, body: Vec<u8>) -> anyhow::Result<Answer> {
        self.call(route, &[], Bytes::from(body), SMALL_ANSWER).await
    }

    pub async fn post_json(&self, route: &Route, v: &impl serde::Serialize, max: usize) -> anyhow::Result<Answer> {
        self.call(route, &[], Bytes::from(serde_json::to_vec(v)?), max.min(MAX_JSON_BODY)).await
    }

    /// `READ(handle, offset, length)`, CRC64-NVMe checked.
    pub async fn read(&self, handle: &str, offset: u64, length: u64) -> anyhow::Result<Bytes> {
        let route = Route::Read { handle: handle.into(), offset, length };
        let a = self.call(&route, &[], Bytes::new(), MAX_READ as usize).await?;
        if a.status != 200 {
            return Err(a.fail(&format!("READ {offset}+{length}")));
        }
        if a.body.len() as u64 != length {
            bail!("READ {offset}+{length}: {} bytes came back", a.body.len());
        }
        if a.crc != Some(crc64(&a.body)) {
            bail!("READ {offset}+{length}: CRC64-NVMe mismatch");
        }
        Ok(a.body)
    }

    /// Upload a scratch file in blocks (each with its CRC64-NVMe, several in
    /// flight), then finish with its size and whole-file CRC64-NVMe. Returns
    /// the core's `x-keep-from`.
    pub async fn upload(&self, job: &str, target: Target, path: &Path) -> anyhow::Result<Option<u64>> {
        let p = path.to_path_buf();
        let (size, crc) = tokio::task::spawn_blocking(move || file_crc(&p)).await??;
        let file = Arc::new(std::fs::File::open(path)?);
        let mut offsets = (0..size.div_ceil(UPLOAD_BLOCK as u64)).map(|i| i * UPLOAD_BLOCK as u64);
        let mut puts = JoinSet::new();
        loop {
            while puts.len() < UPLOADS_IN_FLIGHT {
                let Some(offset) = offsets.next() else { break };
                let (file, me, job) = (file.clone(), self.clone(), job.to_string());
                puts.spawn(async move {
                    let len = (UPLOAD_BLOCK as u64).min(size - offset) as usize;
                    let data = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                        let mut buf = vec![0u8; len];
                        read_exact_at(&file, &mut buf, offset)?;
                        Ok(buf)
                    })
                    .await??;
                    let c = crc64(&data);
                    let route = Route::UploadBlock { job, target, offset };
                    let a = me.call(&route, &[(CRC_HEADER, crc_header_value(c))], Bytes::from(data), SMALL_ANSWER).await?;
                    if a.status != 204 {
                        return Err(a.fail(&format!("upload {}@{offset}", target.name())));
                    }
                    anyhow::Ok(())
                });
            }
            match puts.join_next().await {
                None => break,
                Some(r) => r??,
            }
        }
        let route = Route::UploadFinish { job: job.into(), target };
        let a = self.post_json(&route, &UploadFinish { size, crc }, SMALL_ANSWER).await?;
        if a.status != 204 {
            return Err(a.fail(&format!("finish {}", target.name())));
        }
        Ok(a.keep_from)
    }
}

impl SourceRead for Link {
    fn read<'a>(&'a self, handle: &'a str, offset: u64, length: u64) -> BoxFuture<'a, anyhow::Result<Bytes>> {
        Box::pin(Link::read(self, handle, offset, length))
    }
}

/// Size and CRC64-NVMe of a file.
pub fn file_crc(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut d = crc_turbo::Digest::new(crc_turbo::CrcAlgorithm::Crc64Nvme);
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let r = f.read(&mut buf)?;
        if r == 0 {
            break;
        }
        d.update(&buf[..r]);
        n += r as u64;
    }
    Ok((n, d.finalize()))
}
