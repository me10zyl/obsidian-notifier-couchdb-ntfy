use crate::{
    config::{Couch, endpoint, json},
    e2ee::{Decryptor, MissingVaultSalt},
};
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    path::{Component, Path, PathBuf},
};

#[derive(Deserialize)]
struct Page {
    rows: Vec<Row>,
}
#[derive(Deserialize)]
struct Row {
    id: String,
    doc: Value,
}
#[derive(Deserialize)]
struct Info {
    update_seq: Value,
}

fn auth(request: RequestBuilder, couch: &Couch) -> RequestBuilder {
    match &couch.username {
        Some(user) => request.basic_auth(user, couch.password.as_ref()),
        None => request,
    }
}

pub async fn sequence(client: &Client, couch: &Couch) -> Result<Value> {
    let url = endpoint(&couch.url, &[&couch.database])?;
    let info: Info = json(auth(client.get(url), couch)).await?;
    ensure!(!info.update_seq.is_null(), "CouchDB 缺少有效的 update_seq");
    Ok(info.update_seq)
}

pub async fn snapshot(
    client: &Client,
    couch: &Couch,
    before: &Value,
) -> Result<Vec<(String, String)>> {
    let url = endpoint(&couch.url, &[&couch.database, "_all_docs"])?;
    let mut start = None::<String>;
    let mut docs = HashMap::new();
    loop {
        let mut request = client
            .get(url.clone())
            .query(&[("include_docs", "true"), ("limit", "501")]);
        if let Some(key) = &start {
            request = request.query(&[("startkey", serde_json::to_string(key)?)]);
        }
        let mut page: Page = json(auth(request, couch)).await?;
        ensure!(page.rows.len() <= 501, "CouchDB 返回的分页大小超出预期");
        let next = (page.rows.len() == 501).then(|| page.rows.pop().unwrap().id);
        for row in page.rows {
            ensure!(row.doc.is_object(), "CouchDB 返回无效的文档对象");
            ensure!(
                docs.insert(row.id, row.doc).is_none(),
                "分页期间文档重复，稍后重试"
            );
        }
        if next.is_none() {
            break;
        }
        ensure!(next != start, "CouchDB 分页未推进");
        start = next;
    }
    ensure!(
        &sequence(client, couch).await? == before,
        "CouchDB 在下载期间发生变化，稍后重试"
    );
    let docs = std::sync::Arc::new(docs);
    let decode = |salt| {
        let docs = docs.clone();
        let passphrase = couch.e2ee_passphrase.clone().map(zeroize::Zeroizing::new);
        tokio::task::spawn_blocking(move || {
            notes(
                &docs,
                &mut Decryptor::new(passphrase.as_deref().map(String::as_str), salt),
            )
        })
    };
    match decode(None).await? {
        Err(err) if err.is::<MissingVaultSalt>() => {
            let url = endpoint(
                &couch.url,
                &[
                    &couch.database,
                    "_local",
                    "obsidian_livesync_sync_parameters",
                ],
            )?;
            let params: Value = json(auth(client.get(url), couch))
                .await
                .context("无法读取 LiveSync 同步参数文档，HKDF 解密需要该文档中的 PBKDF2 盐")?;
            let mut salt = [0; 32];
            let encoded = params["pbkdf2salt"]
                .as_str()
                .context("LiveSync 同步参数缺少 pbkdf2salt")?;
            ensure!(
                STANDARD.decode_slice(encoded, &mut salt).ok() == Some(salt.len()),
                "无效的 LiveSync PBKDF2 盐"
            );
            ensure!(
                &sequence(client, couch).await? == before,
                "CouchDB 在下载期间发生变化，稍后重试"
            );
            decode(Some(salt)).await?
        }
        result => result,
    }
}

fn flag(doc: &Value, key: &str) -> bool {
    doc[key].as_bool() == Some(true)
}

fn clean_path(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.contains(['\\', '\0', ':']) && !name.split('/').any(|p| matches!(p, "" | "." | "..")),
        "文档路径不是安全的相对路径"
    );
    let path = Path::new(name);
    ensure!(
        path.components().all(|c| matches!(c, Component::Normal(_))),
        "文档路径不是安全的相对路径"
    );
    Ok(path.to_owned())
}

const COMPRESSED: &str = "\u{000e}LZ\u{001d}";

fn decompress(raw: &str) -> Result<std::borrow::Cow<'_, str>> {
    use std::{borrow::Cow, io::Read};
    Ok(if let Some(payload) = raw.strip_prefix(COMPRESSED) {
        let (was_base64, payload) = payload
            .strip_prefix('~')
            .map_or((false, payload), |p| (true, p));
        let packed = STANDARD
            .decode(payload)
            .context("无效的 LiveSync 压缩数据")?;
        let mut bytes = Vec::new();
        const LIMIT: u64 = 64 * 1024 * 1024;
        flate2::read::DeflateDecoder::new(packed.as_slice())
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .context("LiveSync 解压失败")?;
        ensure!(
            bytes.len() as u64 <= LIMIT,
            "LiveSync 单个 chunk 解压超过 64 MiB"
        );
        Cow::Owned(if was_base64 {
            STANDARD.encode(bytes)
        } else {
            String::from_utf8(bytes)?
        })
    } else {
        Cow::Borrowed(raw)
    })
}

fn legacy_ciphertext(data: &str) -> bool {
    let hex = |part: &str| part.bytes().all(|b| b.is_ascii_hexdigit());
    let payload = |part: &str| {
        part.len() >= 24
            && part.len().is_multiple_of(4)
            && part
                .trim_end_matches('=')
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
    };
    if let Some(data) = data.strip_prefix('%') {
        return data.get(..64).is_some_and(hex) && payload(&data[64..]);
    }
    data.starts_with('[')
        && serde_json::from_str::<[&str; 3]>(data).is_ok_and(|[ct, iv, salt]| {
            iv.len() == 32 && salt.len() == 32 && hex(iv) && hex(salt) && payload(ct)
        })
}

fn wire_data(
    value: &Value,
    encrypted_chunk_id: bool,
    decryptor: &mut Decryptor<'_>,
) -> Result<String> {
    let data = decompress(
        value["data"]
            .as_str()
            .context("LiveSync 内容缺少字符串 data")?,
    )?;
    if flag(value, "e_")
        || data.starts_with("%=")
        || data.starts_with("%~")
        || (encrypted_chunk_id && legacy_ciphertext(&data))
    {
        let plaintext = decryptor.decrypt(&data)?;
        return Ok(decompress(&plaintext)?.into_owned());
    }
    Ok(data.into_owned())
}

fn content(
    doc: &Value,
    kind: &str,
    docs: &HashMap<String, Value>,
    decryptor: &mut Decryptor<'_>,
) -> Result<String> {
    match kind {
        "markdown" => Ok(doc["content"]
            .as_str()
            .context("Markdown 文档缺少字符串 content")?
            .to_owned()),
        "notes" => wire_data(doc, false, decryptor),
        "plain" | "newnote" => {
            let mut result = Vec::new();
            for child in doc["children"]
                .as_array()
                .context("LiveSync 文档缺少 children 数组")?
            {
                let id = child.as_str().context("LiveSync chunk ID 不是字符串")?;
                let chunk = docs
                    .get(id)
                    .filter(|c| c["type"] == "leaf" && !flag(c, "_deleted"))
                    .or_else(|| doc["eden"].get(id))
                    .filter(|c| c.is_object())
                    .ok_or_else(|| anyhow!("缺少 LiveSync chunk（等候同步完整）"))?;
                let data = wire_data(chunk, id.starts_with("h:+"), decryptor)?;
                if kind == "newnote" {
                    result.extend(
                        STANDARD
                            .decode(data.as_bytes())
                            .context("无效的 LiveSync Base64 chunk")?,
                    );
                } else {
                    result.extend_from_slice(data.as_bytes());
                }
            }
            Ok(String::from_utf8(result).context("Markdown 文档不是 UTF-8")?)
        }
        _ => unreachable!(),
    }
}

fn notes(
    docs: &HashMap<String, Value>,
    decryptor: &mut Decryptor<'_>,
) -> Result<Vec<(String, String)>> {
    let mut notes = std::collections::BTreeMap::new();
    for (id, doc) in docs {
        if flag(doc, "deleted")
            || flag(doc, "_deleted")
            || ["_", "i:", "ix:", "ps:"]
                .iter()
                .any(|prefix| id.starts_with(prefix))
        {
            continue;
        }
        let kind = doc["type"].as_str().unwrap_or_else(|| {
            if doc["data"].is_string() && (doc["path"].is_string() || id.ends_with(".md")) {
                "notes"
            } else {
                ""
            }
        });
        if !matches!(kind, "markdown" | "notes" | "plain" | "newnote") {
            continue;
        }
        let name = match doc["path"].as_str() {
            Some(s) => s,
            None if kind == "notes" => id,
            None => anyhow::bail!("Markdown/LiveSync 文档缺少路径"),
        };
        let mut metadata = None;
        let decoded_path;
        let name = if let Some(ciphertext) = name.strip_prefix("/\\:") {
            let plain = decryptor
                .decrypt(ciphertext)
                .context("解密 LiveSync 笔记元数据")?;
            let parsed: Value =
                serde_json::from_str(&plain).map_err(|_| anyhow!("无效的 LiveSync 元数据 JSON"))?;
            metadata = Some(parsed);
            metadata.as_ref().unwrap()["path"]
                .as_str()
                .context("LiveSync 元数据缺少路径")?
        } else if id.starts_with("f:") && name.starts_with('%') {
            decoded_path = decryptor.decrypt(name).context("解密 LiveSync 笔记路径")?;
            &decoded_path
        } else {
            ensure!(!id.starts_with("f:"), "无法识别 LiveSync 混淆路径格式");
            name
        };
        if !name
            .rsplit('.')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("md"))
            || !name.contains('.')
        {
            continue;
        }
        clean_path(name)?;
        let encrypted_eden = ["h:++encrypted", "h:++encrypted-hkdf"];
        let needs_eden = encrypted_eden
            .iter()
            .any(|key| doc["eden"].get(key).is_some());
        let mut decoded;
        let doc = if metadata.is_some() || needs_eden {
            decoded = doc.clone();
            if let Some(meta) = metadata.as_ref()
                && matches!(kind, "plain" | "newnote")
            {
                ensure!(
                    meta["children"].is_array(),
                    "LiveSync 加密元数据缺少 children 数组"
                );
                decoded["children"] = meta["children"].clone();
            }
            if needs_eden {
                let mut eden = serde_json::Map::new();
                for key in encrypted_eden {
                    if let Some(wrapper) = doc["eden"].get(key) {
                        let raw = wrapper["data"]
                            .as_str()
                            .context("LiveSync 加密内联分片缺少 data")?;
                        let plain = decryptor.decrypt(raw).context("解密 LiveSync 内联分片")?;
                        let part: serde_json::Map<String, Value> = serde_json::from_str(&plain)
                            .map_err(|_| anyhow!("无效的 LiveSync 内联分片 JSON"))?;
                        eden.extend(part);
                    }
                }
                decoded["eden"] = Value::Object(eden);
            }
            &decoded
        } else {
            doc
        };
        let text = content(doc, kind, docs, decryptor).context("读取 LiveSync/Markdown 正文")?;
        ensure!(
            notes.insert(name.to_owned(), text).is_none(),
            "快照存在重复的 Markdown 路径"
        );
    }
    Ok(notes.into_iter().collect())
}

pub fn materialize(notes: &[(String, String)], root: &Path) -> Result<tempfile::TempDir> {
    let stage = tempfile::Builder::new()
        .prefix("snapshot-")
        .tempdir_in(root)?;
    for (name, text) in notes {
        let path = stage.path().join(clean_path(name)?);
        fs::create_dir_all(path.parent().unwrap())?;
        use std::io::Write;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?
            .write_all(text.as_bytes())?;
    }
    Ok(stage)
}

// A symlink rename publishes the complete snapshot in one operation on Linux.
pub fn publish(stage: tempfile::TempDir, root: &Path) -> Result<()> {
    let current = root.join("current");
    match fs::symlink_metadata(&current) {
        Ok(meta) => ensure!(
            meta.is_symlink(),
            "vault_dir/current 已存在且不是服务使用的符号链接"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let swap = tempfile::Builder::new().prefix("swap-").tempdir_in(root)?;
    let next = swap.path().join("current");
    let name = stage.path().file_name().unwrap().to_owned();
    std::os::unix::fs::symlink(&name, &next)?;
    fs::rename(next, current)?;
    let _ = stage.keep();
    // Delete only directories with our generated snapshot name in the dedicated root.
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("无法列出旧镜像: {err}");
            return Ok(());
        }
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        if file != name
            && file.to_str().is_some_and(|s| {
                s.strip_prefix("snapshot-").is_some_and(|suffix| {
                    suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            })
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && let Err(err) = fs::remove_dir_all(entry.path())
        {
            eprintln!("清理旧镜像失败: {err}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn mirror_docs_including_live_chunks_and_tombstones() {
        let root = tempfile::tempdir().unwrap();
        let docs = HashMap::from([
            (
                "one".into(),
                json!({"type":"plain","path":"Dir/A.md","children":["h:1","h:2"],"eden":{"h:2":{"data":"世界"}}}),
            ),
            ("h:1".into(), json!({"type":"leaf","data":"hello "})),
            (
                "two".into(),
                json!({"type":"newnote","path":"B.MD","children":["h:3"]}),
            ),
            ("h:3".into(), json!({"type":"leaf","data":"5Lit"})),
            (
                "deleted".into(),
                json!({"type":"plain","path":"gone.md","deleted":true}),
            ),
        ]);
        let stage = materialize(
            &notes(&docs, &mut Decryptor::new(None, None)).unwrap(),
            root.path(),
        )
        .unwrap();
        publish(stage, root.path()).unwrap();
        let current = root.path().join("current");
        assert_eq!(
            fs::read_to_string(current.join("Dir/A.md")).unwrap(),
            "hello 世界"
        );
        assert_eq!(fs::read_to_string(current.join("B.MD")).unwrap(), "中");
        assert!(!current.join("gone.md").exists());
        publish(materialize(&[], root.path()).unwrap(), root.path()).unwrap();
        assert_eq!(fs::read_dir(&current).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }
    fn fixture() -> Value {
        // Generated with upstream octagonal-wheels 0.1.57, not this decoder.
        serde_json::from_str(include_str!("../tests/fixtures/livesync-e2ee.json")).unwrap()
    }

    #[test]
    fn legacy_live_sync_works_with_and_without_markers() {
        let f = fixture();
        let mut d = Decryptor::new(f["passphrase"].as_str(), None);
        for variant in ["v1", "v2", "v3"] {
            assert_eq!(
                wire_data(&json!({"data": f[variant]}), true, &mut d).unwrap(),
                "中文"
            );
        }
        let docs = HashMap::from([
            (
                "f:legacy".into(),
                json!({"type":"plain","path":f["legacy_path"],"children":["h:+legacy"]}),
            ),
            (
                "h:+legacy".into(),
                json!({"type":"leaf","data":f["v2"],"e_":true}),
            ),
        ]);
        assert_eq!(
            notes(&docs, &mut d).unwrap(),
            vec![("目录/Note.md".into(), "中文".into())]
        );
    }

    #[test]
    fn rejects_missing_or_incorrect_e2ee_passphrase_and_corrupt_data() {
        let f = fixture();
        let doc = json!({"data":f["chunk"],"e_":true});
        let mut salt = [0; 32];
        STANDARD
            .decode_slice(f["salt"].as_str().unwrap(), &mut salt)
            .unwrap();
        assert!(
            wire_data(&doc, true, &mut Decryptor::new(None, None))
                .unwrap_err()
                .to_string()
                .contains("couchdb.e2ee_passphrase")
        );
        assert!(wire_data(&doc, true, &mut Decryptor::new(Some("wrong"), Some(salt))).is_err());
        assert!(
            wire_data(
                &json!({"data":"%=broken","e_":true}),
                true,
                &mut Decryptor::new(f["passphrase"].as_str(), Some(salt))
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn couch_paginates_and_reassembles_a_split_task() {
        mock_snapshot(false).await;
    }

    #[tokio::test]
    async fn couch_fetches_salt_and_reassembles_encrypted_path_chunks_and_eden() {
        mock_snapshot(true).await;
    }

    async fn mock_snapshot(encrypted: bool) {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let f = fixture();
            for step in 0..if encrypted { 6 } else { 4 } {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let headers = reader
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                assert!(
                    headers
                        .iter()
                        .any(|h| h.eq_ignore_ascii_case("authorization: Basic dTpw"))
                );
                let response = match step {
                    0 | 3 | 5 => { assert!(request.starts_with("GET /vault HTTP/")); json!({"update_seq":"7-a"}) },
                    4 => {
                        assert!(request.starts_with("GET /vault/_local/obsidian_livesync_sync_parameters HTTP/"));
                        json!({"pbkdf2salt":f["salt"]})
                    },
                    1 => {
                        assert!(request.starts_with("GET /vault/_all_docs?include_docs=true&limit=501 "));
                        let mut rows = (0..499).map(|i| json!({"id":format!("d{i:03}"), "doc":{}})).collect::<Vec<_>>();
                        rows.push(if encrypted {
                            json!({"id":"h:first", "doc":{"type":"leaf","data":f["chunk"],"e_":true}})
                        } else { json!({"id":"h:first", "doc":{"type":"leaf","data":"- [ ] 喝水 10:"}}) });
                        rows.push(json!({"id":"h:second", "doc":{"type":"leaf","data":"00 📅 2026-08-01"}}));
                        json!({"rows":rows})
                    },
                    _ => {
                        assert!(request.contains("&startkey=%22h%3Asecond%22 "));
                        if encrypted {
                            json!({"rows":[{"id":"f:note", "doc":{"type":"plain","path":format!("/\\:{}", f["metadata"].as_str().unwrap()),"children":[],"eden":{"h:++encrypted-hkdf":{"data":f["eden"]}}}}]})
                        } else {
                            json!({"rows":[
                                {"id":"h:second", "doc":{"type":"leaf","data":"00 📅 2026-08-01"}},
                                {"id":"note.md", "doc":{"type":"plain","path":"Note.md","children":["h:first","h:second"]}}
                            ]})
                        }
                    }
                }.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap();
        let c = Couch {
            url: format!("http://{address}"),
            database: "vault".into(),
            username: Some("u".into()),
            password: Some("p".into()),
            e2ee_passphrase: encrypted
                .then(|| fixture()["passphrase"].as_str().unwrap().to_owned()),
        };
        let seq = sequence(&client, &c).await.unwrap();
        let notes = snapshot(&client, &c, &seq).await.unwrap();
        server.join().unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].0,
            if encrypted {
                "目录/Note.md"
            } else {
                "Note.md"
            }
        );
        assert_eq!(
            crate::tasks::scan(&notes[0].0, &notes[0].1)[0].description,
            "喝水"
        );
    }

    #[test]
    fn decodes_compressed_live_chunks() {
        for (prefix, encoded) in [("", "e7JjLQA="), ("~", "e7JjLQA=")] {
            let doc = json!({"data": format!("{COMPRESSED}{prefix}{encoded}")});
            let mut expected = "中".to_string();
            if prefix == "~" {
                expected = STANDARD.encode(expected);
            }
            assert_eq!(
                wire_data(&doc, false, &mut Decryptor::new(None, None)).unwrap(),
                expected
            );
        }
    }
    #[test]
    fn rejects_unsafe_or_incomplete_snapshots() {
        for path in ["../a.md", "/a.md", "x/../a.md", "x\\a.md", "x//a.md"] {
            assert!(clean_path(path).is_err());
        }
        let root = tempfile::tempdir().unwrap();
        for doc in [
            json!({"type":"plain","path":"A.md","children":["h:1"]}),
            json!({"type":"plain","path":"/\\:ciphertext","children":[]}),
        ] {
            assert!(
                notes(
                    &HashMap::from([("a".into(), doc)]),
                    &mut Decryptor::new(None, None)
                )
                .is_err()
            );
        }
        assert!(!root.path().join("current").exists());
    }
}
