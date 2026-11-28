use super::*;
use std::{collections::BTreeMap, sync::Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
type Files = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

// A stream peer for the pinned idevice client. Deliberately returns short reads
// and injects one failed AFC operation without closing the session.
fn peer(files: Files, fail_read_at: Option<usize>, fail_write_at: Option<usize>) -> AfcClient {
    peer_with_links(files, fail_read_at, fail_write_at, true)
}
fn peer_with_links(
    files: Files,
    fail_read_at: Option<usize>,
    fail_write_at: Option<usize>,
    links: bool,
) -> AfcClient {
    let (stream, mut server) = tokio::io::duplex(65536);
    tokio::spawn(async move {
        let mut path = String::new();
        let mut pos = 0;
        loop {
            let mut header = [0u8; 40];
            if server.read_exact(&mut header).await.is_err() {
                break;
            }
            let word = |b: &[u8]| u64::from_le_bytes(b[..8].try_into().unwrap());
            let length = word(&header[8..]) as usize - 40;
            let mut body = vec![0; length];
            server.read_exact(&mut body).await.unwrap();
            let op = word(&header[32..]);
            let name = |b: &[u8]| {
                String::from_utf8(b.to_vec())
                    .unwrap()
                    .trim_end_matches('\0')
                    .to_string()
            };
            let mut result = 1u64;
            let mut args = Vec::new();
            let mut bytes = Vec::new();
            let mut status = 0u64;
            {
                let mut db = files.lock().unwrap();
                match op {
                    10 => {
                        let key = name(&body);
                        if let Some(data) = db.get(&key) {
                            result = 2;
                            bytes=format!("st_size\0{}\0st_blocks\01\0st_birthtime\00\0st_mtime\00\0st_nlink\01\0st_ifmt\0S_IFREG\0",data.len()).into_bytes();
                        } else {
                            status = 8;
                        }
                    }
                    13 => {
                        path = name(&body[8..]);
                        let mode = word(&body);
                        pos = 0;
                        if mode == 2 {
                            db.entry(path.clone()).or_default();
                        }
                        if mode == 5 {
                            pos = db.entry(path.clone()).or_default().len();
                        }
                        if db.contains_key(&path) {
                            result = 14;
                            args = 1u64.to_le_bytes().to_vec();
                        } else {
                            status = 8;
                        }
                    }
                    15 => {
                        let n = word(&body[8..]) as usize;
                        if fail_read_at.is_some_and(|k| pos >= k) {
                            status = 5;
                        } else {
                            let data = &db[&path];
                            let end = (pos + n.min(200_003)).min(data.len());
                            bytes = data[pos..end].to_vec();
                            pos = end;
                            result = 2;
                        }
                    }
                    16 => {
                        if fail_write_at.is_some_and(|k| pos >= k) {
                            status = 5;
                        } else {
                            let data = db.get_mut(&path).unwrap();
                            let end = pos + body.len() - 8;
                            data.resize(data.len().max(end), 0);
                            data[pos..end].copy_from_slice(&body[8..]);
                            pos += body.len() - 8;
                        }
                    }
                    17 => {
                        assert_eq!(word(&body[8..]), 0);
                        pos = word(&body[16..]) as usize;
                    }
                    18 => {
                        result = 19;
                        args = (pos as u64).to_le_bytes().to_vec();
                    }
                    20 => (),
                    9 => {
                        let dest = name(&body);
                        if db.contains_key(&dest) {
                            status = 16;
                        } else {
                            db.insert(dest, vec![]);
                        }
                    }
                    24 => {
                        let mut paths = body.split(|b| *b == 0);
                        let src = name(paths.next().unwrap());
                        let dest = name(paths.next().unwrap());
                        if let Some(data) = db.remove(&src) {
                            db.insert(dest, data);
                        } else {
                            status = 8;
                        }
                    }
                    28 if !links => status = 15,
                    28 => {
                        assert_eq!(word(&body), 1);
                        let mut names = body[8..].split(|b| *b == 0);
                        let old = name(names.next().unwrap());
                        let new = name(names.next().unwrap());
                        if db.contains_key(&new) {
                            status = 16;
                        } else {
                            let data = db[&old].clone();
                            db.insert(new, data);
                        }
                    }
                    8 => {
                        db.remove(&name(&body));
                    }
                    _ => panic!("Unexpected AFC opcode {op}"),
                }
            }
            if result == 1 {
                args = status.to_le_bytes().to_vec();
            }
            let len = 40 + args.len();
            header[8..16].copy_from_slice(&((len + bytes.len()) as u64).to_le_bytes());
            header[16..24].copy_from_slice(&(len as u64).to_le_bytes());
            header[32..40].copy_from_slice(&result.to_le_bytes());
            if server.write_all(&header).await.is_err() {
                break;
            }
            server.write_all(&args).await.unwrap();
            server.write_all(&bytes).await.unwrap();
        }
    });
    AfcClient::new(idevice::Idevice::new(Box::new(stream), "turbo-test"))
}
#[tokio::test]
async fn interrupted_download_reuses_only_verified_segments() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let data: Vec<_> = (0..SEGMENT + 143211)
        .map(|i| ((i >> 20) ^ i) as u8)
        .collect();
    let files = Files::default();
    files.lock().unwrap().insert("/item".into(), data.clone());
    let mut clients = vec![pool_client(peer(files.clone(), Some(SEGMENT), None))];
    let info = clients[0].lock().await.get_file_info("/item").await?;
    let e = Entry {
        local: tmp.path().join("item"),
        remote: "/item".into(),
        size: data.len(),
        stamp: info.modified.to_string(),
        upload: false,
    };
    assert!(
        download(&mut clients, &e, "test", 262144, &Meter::default())
            .await
            .is_err()
    );
    assert!(!e.local.exists());
    let mut clients = vec![
        pool_client(peer(files.clone(), None, None)),
        pool_client(peer(files.clone(), None, None)),
    ];
    let m = Meter::default();
    download(&mut clients, &e, "test", 4194304, &m).await?;
    assert_eq!(m.reused.load(Relaxed), SEGMENT as u64);
    assert_eq!(fs::read(&e.local)?, data);
    fs::write(&e.local, vec![0; e.size])?;
    assert!(download(&mut clients, &e, "test", 65536, &m).await.is_err());
    assert!(fs::read(&e.local)?.iter().all(|&b| b == 0));
    Ok(())
}
#[tokio::test]
async fn interrupted_upload_checks_prefix_and_publishes_exclusively() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let local = tmp.path().join("u");
    let data: Vec<_> = (0..300000).map(|i| (i * 31) as u8).collect();
    fs::write(&local, &data)?;
    let e = Entry {
        local,
        remote: "/u".into(),
        size: data.len(),
        stamp: String::new(),
        upload: true,
    };
    let files = Files::default();
    let c = [pool_client(peer(files.clone(), None, Some(65536)))];
    assert!(
        upload(&c, &e, "test", 65536, &Meter::default())
            .await
            .is_err()
    );
    assert!(!files.lock().unwrap().contains_key("/u"));
    let part = files.lock().unwrap().keys().next().unwrap().clone();
    let c = [pool_client(peer(files.clone(), None, None))];
    files.lock().unwrap().get_mut(&part).unwrap()[0] ^= 1;
    assert!(
        upload(&c, &e, "test", 65536, &Meter::default())
            .await
            .is_err()
    );
    assert_eq!(files.lock().unwrap()[&part].len(), 65536);
    files.lock().unwrap().get_mut(&part).unwrap()[0] ^= 1;
    let m = Meter::default();
    upload(&c, &e, "test", 65536, &m).await?;
    assert_eq!(m.reused.load(Relaxed), 65536);
    assert_eq!(files.lock().unwrap()["/u"], data);
    files.lock().unwrap().get_mut("/u").unwrap()[0] ^= 1;
    assert!(upload(&c, &e, "test", 65536, &m).await.is_err());
    Ok(())
}
#[test]
fn local_publish_preserves_existing_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let part = temp.path().join("pending");
    let dest = temp.path().join("complete");
    fs::write(&part, b"new data")?;
    fs::write(&dest, b"existing data")?;
    assert!(publish_local(&part, &dest).is_err());
    assert_eq!(fs::read(&dest)?, b"existing data");
    assert_eq!(fs::read(&part)?, b"new data");
    Ok(())
}

#[tokio::test]
async fn striped_upload_recovers_a_hole_before_the_last_completed_range() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let local = tmp.path().join("striped");
    let data: Vec<_> = (0..SEGMENT * 2 + 123)
        .map(|i| ((i >> 20) ^ i) as u8)
        .collect();
    fs::write(&local, &data)?;
    let e = Entry {
        local,
        remote: "/striped".into(),
        size: data.len(),
        stamp: String::new(),
        upload: true,
    };
    let files = Files::default();
    let lanes = [
        pool_client(peer(files.clone(), None, None)),
        pool_client(peer(files.clone(), None, Some(SEGMENT))),
    ];
    let meter = Meter::default();
    assert!(upload(&lanes, &e, "test", 262144, &meter).await.is_err());
    assert!(!files.lock().unwrap().contains_key("/striped"));
    assert_eq!(meter.peak_writers.load(Relaxed), 2);
    let lanes = [pool_client(peer(files.clone(), None, None))];
    let meter = Meter::default();
    upload(&lanes, &e, "test", 1048576, &meter).await?;
    assert_eq!(meter.reused.load(Relaxed), (SEGMENT + 123) as u64);
    assert_eq!(meter.copied.load(Relaxed), SEGMENT as u64);
    assert_eq!(files.lock().unwrap()["/striped"], data);
    Ok(())
}

#[tokio::test]
async fn four_mib_blocks_stream_short_replies_and_tail() -> Result<()> {
    let size = 4 * 1024 * 1024 + 173;
    let data: Vec<_> = (0..size).map(|i| ((i >> 18) ^ i) as u8).collect();
    let files = Files::default();
    files.lock().unwrap().insert("/test".into(), data.clone());
    let mut client = peer(files, None, None);
    let mut fd = client.open("/test", AfcFopenMode::RdOnly).await?;
    let mut observed = Vec::new();
    read_blocks(&mut fd, size, 4 << 20, |piece| {
        assert!(piece.len() <= AFC_IO_LIMIT);
        observed.extend_from_slice(piece);
        Ok(())
    })
    .await?;
    fd.close().await?;
    assert_eq!(observed, data);
    assert_eq!(write_buffer(4 << 20)?.len(), AFC_IO_LIMIT);
    Ok(())
}

#[tokio::test]
async fn verified_legacy_part_publishes_without_any_upload_and_retry_is_idempotent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let local = tmp.path().join("original.bin");
    let content = b"already uploaded";
    fs::write(&local, content)?;
    let e = Entry {
        local,
        remote: "/Documents/original.bin".into(),
        size: content.len(),
        stamp: String::new(),
        upload: true,
    };
    let expected = hash_reader(content.as_slice())?;
    let state = State::open(&e, "mock-documents", &format!("{expected:?}"))?;
    let part = child("/Documents", &state.name())?;
    drop(state);
    let files = Files::default();
    files.lock().unwrap().insert(part.clone(), content.to_vec());
    let clients = [pool_client(peer_with_links(
        files.clone(),
        None,
        Some(0),
        false,
    ))];
    let meter = Meter::default();
    upload(&clients, &e, "mock-documents", 65536, &meter).await?;
    let saved = e.remote.clone();
    assert_eq!(files.lock().unwrap().len(), 1);
    assert_eq!(files.lock().unwrap()[&saved], content);
    assert!(!files.lock().unwrap().contains_key(&part));
    upload(&clients, &e, "mock-documents", 65536, &meter).await?;
    assert_eq!(meter.copied.load(Relaxed), 0);
    assert_eq!(meter.reused.load(Relaxed), 2 * content.len() as u64);
    assert_eq!(files.lock().unwrap().len(), 1);
    files
        .lock()
        .unwrap()
        .insert(saved.clone(), b"other contents".to_vec());
    assert!(
        upload(&clients, &e, "mock-documents", 65536, &meter)
            .await
            .is_err()
    );
    assert_eq!(files.lock().unwrap()[&saved], b"other contents");
    Ok(())
}

#[tokio::test]
#[ignore = "creates and cleans only a new synthetic test directory in a file-sharing app"]
async fn usb_documents_publish_legacy_part() -> Result<()> {
    let mut mux = UsbmuxdConnection::default().await?;
    let devices = mux.get_devices().await?;
    if devices.len() != 1
        || !matches!(
            devices[0].connection_type,
            idevice::usbmuxd::Connection::Usb
        )
    {
        return Err("Expected one USB device".into());
    }
    let provider = devices[0].to_provider(UsbmuxdAddr::default(), "afc-publish-test");
    let mut proxy = InstallationProxyClient::connect(&provider).await?;
    for (id, info) in proxy.get_apps(Some("User"), None).await? {
        if info
            .as_dictionary()
            .and_then(|d| d.get("UIFileSharingEnabled"))
            .and_then(|v| v.as_boolean())
            != Some(true)
        {
            continue;
        }
        let mode = AfcMode::Documents(id);
        let Ok(mut c) = connect_afc(&provider, &mode).await else {
            continue;
        };
        let root = format!("/Documents/AFCTurbo-Test-{}", uuid::Uuid::new_v4());
        c.mk_dir(&root).await?;
        let result = async {
            let scope = format!("{}:{mode:?}", provider.udid);
            let tmp = tempfile::tempdir()?;
            let local = tmp.path().join("payload.bin");
            let data = vec![75u8; 65537];
            fs::write(&local, &data)?;
            let e = Entry {
                local,
                remote: child(&root, "payload.bin")?,
                size: data.len(),
                stamp: String::new(),
                upload: true,
            };
            let digest = hash_reader(data.as_slice())?;
            let state = State::open(&e, &scope, &format!("{digest:?}"))?;
            let part = child(&root, &state.name())?;
            drop(state);
            let mut fd = c.open(&part, AfcFopenMode::WrOnly).await?;
            let written = fd.write_entire(&data).await;
            fd.close().await?;
            written?;
            let clients = [pool_client(connect_afc(&provider, &mode).await?)];
            let meter = Meter::default();
            upload(&clients, &e, &scope, 65536, &meter).await?;
            let saved = e.remote.clone();
            assert_eq!(
                remote_hash(
                    &mut c,
                    &saved,
                    e.size,
                    65536,
                    &*meter.checks.begin(&saved, "测试", e.size)
                )
                .await?,
                digest
            );
            assert!(stat(&mut c, &part).await?.is_none());
            assert_eq!(meter.copied.load(Relaxed), 0);
            assert_eq!(meter.reused.load(Relaxed), 65537);
            assert_eq!(
                c.list_dir(&root)
                    .await?
                    .into_iter()
                    .filter(|n| n != "." && n != "..")
                    .collect::<Vec<_>>(),
                vec!["payload.bin"]
            );
            println!("Published directly, only payload.bin present, 0 new upload bytes");
            Ok::<(), TransferError>(())
        }
        .await;
        c.remove_all(&root).await?;
        return result;
    }
    Err("No accessible file-sharing app".into())
}

#[test]
fn checked_rename_locks_the_destination_across_sources() -> Result<()> {
    let scope = uuid::Uuid::new_v4().to_string();
    let first = lock_publish_path(&scope, "/Documents//file")?;
    assert!(lock_publish_path(&scope, "/documents/file").is_err());
    drop(first);
    assert!(lock_publish_path(&scope, "/Documents/file").is_ok());
    Ok(())
}

#[tokio::test]
async fn verification_tracks_actual_hash_input_across_short_reads() -> Result<()> {
    let checks = Checks::default();
    let path = "/Documents/相册繁體.bin";
    let data = vec![8; 1_317_103];
    let pass = checks.begin(path, "测试", data.len());
    let files = Files::default();
    files.lock().unwrap().insert(path.into(), data.clone());
    let mut client = peer(files, None, None);
    let local = checks.begin(path, "本地", data.len());
    assert_eq!(checks.current().unwrap().1, 1);
    let mid = 65000;
    assert_eq!(
        local_hash(&data[..mid], &local)?,
        hash_reader(&data[..mid])?
    );
    assert_eq!(local.bytes(), mid as u64);
    assert_eq!(
        remote_hash(&mut client, path, data.len(), 4 << 20, &pass).await?,
        hash_reader(&data[..])?
    );
    assert_eq!(pass.bytes(), data.len() as u64);
    drop(pass);
    assert_eq!(checks.current().unwrap().0.phase, "本地");
    drop(local);
    assert!(checks.current().is_none());
    Ok(())
}
