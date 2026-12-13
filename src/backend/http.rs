use super::*;
use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited, StreamBody};
use hyper::{
    body::{Frame, Incoming},
    server::conn::http1,
    service::service_fn,
    Request, Response,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::io::{Seek, SeekFrom};
use tokio::io::AsyncReadExt;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;
type Reply = Response<Body>;
pub(super) async fn serve(
    socket: TcpListener,
    app: BackendSession,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let Ok(listener) = tokio::net::TcpListener::from_std(socket) else {
        return;
    };
    let limit = Arc::new(tokio::sync::Semaphore::new(64));
    loop {
        let conn = tokio::select! {_=&mut stop=>break,result=listener.accept()=>result};
        let Ok((stream, _)) = conn else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let handler = service_fn(move |req| {
                let session = app.clone();
                async move {
                    let head = req.method() == "HEAD";
                    let mut reply = respond(req, session).await.unwrap_or_else(
                        |ApiError(status, code, msg, extra)| {
                            if status == 204 {
                                return Response::builder().status(204).body(body(vec![])).unwrap();
                            }
                            let mut out =
                                json!({"ok":false,"status":status,"code":code,"error":msg});
                            if let V::Object(map) = extra {
                                out.as_object_mut().unwrap().extend(map)
                            }
                            json_response(status, out)
                        },
                    );
                    if head {
                        *reply.body_mut() = body(Vec::new())
                    }
                    for (k,v) in [
                        ("x-content-type-options","nosniff"),
                        ("referrer-policy","no-referrer"),
                        ("cross-origin-resource-policy","same-origin"),
                        ("cache-control","no-store"),
                        ("content-security-policy","default-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"),
                    ] {
                        reply.headers_mut().insert(k,hyper::header::HeaderValue::from_static(v));
                    }
                    Ok::<_, std::convert::Infallible>(reply)
                }
            });
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(15))
                .max_buf_size(32768)
                .serve_connection(TokioIo::new(stream), handler)
                .await;
        });
    }
}
fn body(b: Vec<u8>) -> Body {
    Full::new(Bytes::from(b))
        .map_err(|x| match x {})
        .boxed_unsync()
}
fn json_response(status: u16, data: V) -> Reply {
    let b = data.to_string().into_bytes();
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("content-length", b.len())
        .body(body(b))
        .unwrap()
}
fn query(raw: &str) -> Res<V> {
    let mut obj = json!({});
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        if obj.get(k.as_ref()).is_some() {
            return Err(invalid());
        }
        obj[k.as_ref()] = V::String(v.into_owned());
    }
    Ok(obj)
}
async fn respond(req: Request<Incoming>, app: BackendSession) -> Res<Reply> {
    let (parts, input) = req.into_parts();
    let headers = parts.headers;
    let header = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let method = parts.method.as_str();
    let read = matches!(method, "GET" | "HEAD");
    let port = app.url.port().unwrap();
    let origin = app.url.origin().ascii_serialization();
    let expected = app.cookie();
    if header("host") != format!("127.0.0.1:{port}")
        || ["origin", "host", "cookie"]
            .iter()
            .any(|k| headers.get_all(*k).iter().count() > 1)
        || !header("cookie").split(';').any(|c| c.trim() == expected)
        || ((!read || headers.contains_key("origin")) && header("origin") != origin)
    {
        return Err(err(403, "forbidden", "拒绝访问。"));
    }
    let path = percent_encoding::percent_decode_str(parts.uri.path())
        .decode_utf8()
        .map_err(|_| invalid())?
        .into_owned();
    let p = if read {
        query(parts.uri.query().unwrap_or_default())?
    } else {
        if !matches!(method, "POST" | "PUT")
            || header("content-type").split(';').next() != Some("application/json")
            || !headers.contains_key("content-length")
            || headers.contains_key("transfer-encoding")
        {
            return Err(invalid());
        }
        let b = tokio::time::timeout(
            Duration::from_secs(15),
            Limited::new(input, 1 << 20).collect(),
        )
        .await
        .map_err(|_| invalid())?
        .map_err(|_| err(413, "too_large", "请求超过上限。"))?
        .to_bytes();
        let p: V = serde_json::from_slice(&b).map_err(|_| invalid())?;
        if !p.is_object() {
            return Err(invalid());
        }
        p
    };
    tokio::task::spawn_blocking(move || {
        let state = &app.state;
        if read
            && (!path.starts_with("/api/")
                || matches!(path.as_str(), "/api/trash/file" | "/api/cover"))
        {
            let file = state.resource(&path, &p)?;
            return stream(file, &headers);
        }
        let result = state.route(parts.method.as_str(), &path, &p)?;
        Ok(json_response(200, result))
    })
    .await
    .map_err(|_| io_error())?
}
fn range(raw: &str, len: u64) -> Option<(u64, u64)> {
    let (a, b) = raw.strip_prefix("bytes=")?.split_once('-')?;
    let last = len.checked_sub(1)?;
    let start = if a.is_empty() {
        len.saturating_sub(b.parse().ok()?)
    } else {
        a.parse().ok()?
    };
    let end = if a.is_empty() || b.is_empty() {
        last
    } else {
        last.min(b.parse().ok()?)
    };
    (start <= end).then_some((start, end))
}
fn stream(file: PathBuf, headers: &hyper::HeaderMap) -> Res<Reply> {
    let meta = regular(&file)?;
    let len = meta.len();
    let stamp = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let etag = format!("\"{len:x}-{stamp:x}\"");
    let mut reply = Response::builder()
        .header("accept-ranges", "bytes")
        .header("etag", &etag)
        .header(
            "content-type",
            mime_guess::from_path(&file)
                .first_or_octet_stream()
                .as_ref(),
        );
    if headers
        .get("if-none-match")
        .is_some_and(|v| v == etag.as_str())
    {
        return Ok(reply.status(304).body(body(vec![])).unwrap());
    }
    let mut input = fs::File::open(file)?;
    let size = if let Some(r) = headers
        .get("range")
        .filter(|_| headers.get("if-range").is_none_or(|v| v == etag.as_str()))
    {
        let Some((a, b)) = range(r.to_str().unwrap_or(""), len) else {
            return Ok(reply
                .status(416)
                .header("content-range", format!("bytes */{len}"))
                .body(body(vec![]))
                .unwrap());
        };
        input.seek(SeekFrom::Start(a))?;
        reply = reply
            .status(206)
            .header("content-range", format!("bytes {a}-{b}/{len}"));
        b - a + 1
    } else {
        len
    };
    let reader = tokio::fs::File::from_std(input).take(size);
    let frames = tokio_util::io::ReaderStream::with_capacity(reader, 65536).map_ok(Frame::data);
    Ok(reply
        .header("content-length", size)
        .body(StreamBody::new(frames).boxed_unsync())
        .unwrap())
}
#[test]
fn byte_ranges() {
    assert_eq!(range("bytes=2-4", 6), Some((2, 4)));
    assert_eq!(range("bytes=-2", 6), Some((4, 5)));
    assert_eq!(range("bytes=0-", 6), Some((0, 5)));
    for raw in ["bytes=7-", "bytes=4-2", "bytes=1-2,3-4", "bytes=-0"] {
        assert_eq!(range(raw, 6), None)
    }
}
