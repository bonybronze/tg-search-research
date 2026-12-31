use ort::session::Session;
use serde_json::{json, Value};
use std::{collections::HashSet, fs::File, io::Read};
use tiny_http::{Header, Response, Server};
use tokenizers::{Tokenizer, TruncationParams};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const D: usize = 384;
struct Engine {
    tok: Tokenizer,
    net: Session,
    docs: Vec<(Value, [f32; D])>,
}
fn unpack(name: &str) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    zstd::Decoder::new(File::open(name)?)?
        .take(160 << 20)
        .read_to_end(&mut b)?;
    Ok(b)
}
impl Engine {
    fn load() -> Result<Self> {
        let mut tok = Tokenizer::from_bytes(unpack("tokenizer.zst")?)?;
        tok.with_truncation(Some(TruncationParams {
            max_length: 192,
            ..Default::default()
        }))?;
        tok.with_padding(None);
        let net = Session::builder()?
            .with_intra_threads(4)?
            .with_inter_threads(1)?
            .commit_from_memory(&unpack("model.zst")?)?;
        let buf = unpack("docs.zst")?;
        let mut src = &buf[..];
        let mut docs = vec![];
        while !src.is_empty() {
            let mut len = [0; 4];
            src.read_exact(&mut len)?;
            let (meta, rest) = src
                .split_at_checked(u32::from_le_bytes(len) as usize)
                .ok_or("invalid doc")?;
            let mut v = [0.; D];
            src = rest;
            for x in &mut v {
                let mut b = [0; 4];
                src.read_exact(&mut b)?;
                *x = f32::from_le_bytes(b);
            }
            docs.push((serde_json::from_slice(meta)?, v));
        }
        if docs.is_empty() {
            return Err("empty index".into());
        }
        Ok(Self { tok, net, docs })
    }
    fn search(&self, q: &str) -> Result<Value> {
        let e = self.tok.encode(format!("query: {q}"), true)?;
        let n = e.len();
        let arr = |v: &[u32]| ndarray::Array2::from_shape_fn((1, n), |(_, i)| v[i] as i64);
        let out=self.net.run(ort::inputs!["input_ids"=>arr(e.get_ids()),"attention_mask"=>arr(e.get_attention_mask()),"token_type_ids"=>ndarray::Array2::<i64>::zeros((1,n))]?)?;
        let h = out["last_hidden_state"].try_extract_tensor::<f32>()?;
        if h.shape() != [1, n, D] {
            return Err("shape".into());
        }
        let mut v = [0f32; D];
        for row in h.as_slice().ok_or("layout")?.chunks_exact(D) {
            for (x, y) in v.iter_mut().zip(row) {
                *x += y
            }
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if !(norm > 0.) {
            return Err("zero embedding".into());
        }
        for x in &mut v {
            *x /= norm;
        }
        let mut scores: Vec<_> = self
            .docs
            .iter()
            .map(|(m, d)| {
                let s = d.iter().zip(&v).map(|(a, b)| a * b).sum::<f32>();
                ((s as f64 * 1e6).round() / 1e6, m)
            })
            .collect();
        scores.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut seen = HashSet::new();
        let mut hits = vec![];
        for (s, m) in scores.into_iter().take(16) {
            if s < 0.82 {
                break;
            }
            let mut key = m["body"]
                .as_str()
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            if key.is_empty() {
                key = m["link"].to_string()
            }
            if seen.insert(key) {
                let mut hit = m.clone();
                hit["vector_score"] = json!(s);
                hits.push(hit);
                if hits.len() == 5 {
                    break;
                }
            }
        }
        Ok(json!(hits))
    }
}
fn main() -> Result<()> {
    let e = Engine::load()?;
    e.search("local encoder warmup")?;
    let server = Server::http("127.0.0.1:18090")?;
    for req in server.incoming_requests() {
        let (path, args) = req.url().split_once('?').unwrap_or((req.url(), ""));
        let (code, data) = match path {
            "/health" => (
                200,
                json!({"ok":true,"documents":e.docs.len(),"model":"multilingual-e5-small"}),
            ),
            "/search" if args.len() < 1200 => {
                let q = url::form_urlencoded::parse(args.as_bytes())
                    .find(|(k, _)| k == "q")
                    .map(|(_, v)| v)
                    .unwrap_or_default();
                let q = q.trim();
                if !(8..=64).contains(&q.chars().count()) || q.contains('\0') {
                    (400, json!([]))
                } else {
                    match e.search(q) {
                        Ok(h) => (200, h),
                        Err(_) => (500, json!([])),
                    }
                }
            }
            _ => (404, json!([])),
        };
        let _ = req.respond(
            Response::from_string(data.to_string())
                .with_status_code(code)
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap())
                .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap()),
        );
    }
    Ok(())
}
