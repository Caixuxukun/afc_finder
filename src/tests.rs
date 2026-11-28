use super::turbo::*;
use super::*;
use std::{fs, io::Write, time::Instant};

#[test]
fn rejects_windows_aliases_and_non_components() {
    for bad in [
        "",
        "..",
        ".",
        "..\\parent",
        "a/b",
        "x:",
        "NUL.txt",
        "a.",
        "COM¹.log",
        "lpt9",
        "trailing ",
    ] {
        assert!(!safe_name(bad), "{bad}");
    }
    for good in ["file.tar.gz", "相册 1", "a..b", "com10"] {
        assert!(safe_name(good));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires one trusted USB device; creates and removes a uniquely named synthetic test folder"]
async fn trusted_usb_roundtrip() -> std::result::Result<(), TransferError> {
    let mut mux = UsbmuxdConnection::default().await?;
    let mut devs = mux.get_devices().await?;
    if devs.len() != 1 || !matches!(devs[0].connection_type, idevice::usbmuxd::Connection::Usb) {
        return Err("Connect exactly one trusted USB device".into());
    }
    let provider = devs
        .remove(0)
        .to_provider(UsbmuxdAddr::default(), "afc-turbo-test");
    let mode = AfcMode::Root;
    let mut control = connect_afc(&provider, &mode).await?;
    let name = format!("AFCTurbo-Test-{}", uuid::Uuid::new_v4());
    let remote = format!("/{name}");
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    let nested = source.join("nested");
    fs::create_dir_all(&nested)?;
    fs::write(nested.join("empty.bin"), [])?;
    fs::write(nested.join("small.bin"), b"AFC Finder Turbo")?;
    let large = source.join("payload.bin");
    let mut file = fs::File::create_new(&large)?;
    let buf: Vec<u8> = (0..1 << 20)
        .map(|i: usize| (i.wrapping_mul(37) ^ (i >> 12)) as u8)
        .collect();
    for _ in 0..256 {
        file.write_all(&buf)?;
    }
    file.sync_all()?;
    drop(file);
    if control.get_device_info().await?.free_bytes < 1 << 30 {
        return Err("Need 1 GiB of free device storage for test".into());
    }
    control.mk_dir(&remote).await?;
    let result = async {
        let (tx, _rx) = unbounded_channel();
        let opt = Options::default();
        let now = Instant::now();
        let summary = run(
            &provider,
            &mode,
            vec![Job::Upload(source, remote.clone())],
            opt,
            &tx,
        )
        .await?;
        println!(
            "USB UP (directory): {summary}, {:.2} wall MB/s",
            268435472.0 / now.elapsed().as_secs_f64() / 1e6
        );
        let folders = control.list_dir(&remote).await?;
        let batch = folders
            .iter()
            .find(|s| s.starts_with("AFC Turbo "))
            .ok_or("Missing private device folder")?;
        let remote = format!("{remote}/{batch}");
        for lanes in [1, 4, 8, 16] {
            let now = Instant::now();
            let summary = run(
                &provider,
                &mode,
                vec![Job::Upload(large.clone(), remote.clone())],
                Options {
                    lanes,
                    block: 4 << 20,
                    ..opt
                },
                &tx,
            )
            .await?;
            println!(
                "USB SINGLE UP {lanes} x 4 MiB: {summary}, {:.2} wall MB/s",
                268435456.0 / now.elapsed().as_secs_f64() / 1e6
            );
            // The loop keeps storage bounded on the device. Remove only this test's generated file.
            let batch = summary
                .split(" · device folder ")
                .nth(1)
                .ok_or("Missing upload path")?;
            if !batch.starts_with(&format!("{remote}/AFC Turbo ")) {
                return Err("Unexpected test destination".into());
            }
            control.remove(&format!("{batch}/payload.bin")).await?;
            control.remove(batch).await?;
        }
        for (lanes, block) in [
            (1, 65536),
            (2, 262144),
            (4, 1048576),
            (8, 4194304),
            (16, 4194304),
        ] {
            let copy = tmp.path().join(format!("download-{lanes}.bin"));
            let now = Instant::now();
            let summary = run(
                &provider,
                &mode,
                vec![Job::Download(
                    format!("{remote}/source/payload.bin"),
                    copy.clone(),
                )],
                Options {
                    lanes,
                    block,
                    ..opt
                },
                &tx,
            )
            .await?;
            println!(
                "USB DOWN ({lanes} lanes, {block} bytes): {summary}, {:.2} wall MB/s",
                268435456.0 / now.elapsed().as_secs_f64() / 1e6
            );
            assert_eq!(hash(&large)?, hash(&copy)?);
        }
        let copied = tmp.path().join("nested-copy");
        run(
            &provider,
            &mode,
            vec![Job::Download(
                format!("{remote}/source/nested"),
                copied.clone(),
            )],
            opt,
            &tx,
        )
        .await?;
        assert_eq!(fs::read(copied.join("small.bin"))?, b"AFC Finder Turbo");
        assert_eq!(fs::metadata(copied.join("empty.bin"))?.len(), 0);
        let outbound = tmp.path().join("exchange.txt");
        fs::write(&outbound, b"mixed batch")?;
        let inbound = tmp.path().join("exchange-in.bin");
        run(
            &provider,
            &mode,
            vec![
                Job::Upload(outbound, remote.clone()),
                Job::Download(format!("{remote}/source/nested/small.bin"), inbound.clone()),
            ],
            opt,
            &tx,
        )
        .await?;
        assert_eq!(fs::read(inbound)?, b"AFC Finder Turbo");
        Ok::<(), TransferError>(())
    }
    .await;
    control
        .remove_all(&remote)
        .await
        .map_err(|e| format!("Cleanup of {remote} failed: {e}; test result {result:?}"))?;
    result
}
fn hash(path: &Path) -> std::io::Result<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut h)?;
    Ok(h.finalize().to_vec())
}
#[tokio::test]
#[ignore = "reads the Documents directory listing of one file-sharing app on a trusted USB device"]
async fn trusted_usb_house_arrest() -> std::result::Result<(), TransferError> {
    let mut mux = UsbmuxdConnection::default().await?;
    let devs = mux.get_devices().await?;
    if devs.len() != 1 || !matches!(devs[0].connection_type, idevice::usbmuxd::Connection::Usb) {
        return Err("Expected a single USB device".into());
    }
    let provider = devs[0].to_provider(UsbmuxdAddr::default(), "afc-turbo-sharing-test");
    let mut proxy = InstallationProxyClient::connect(&provider).await?;
    let apps = proxy.get_apps(Some("User"), None).await?;
    for (id, info) in apps {
        if info
            .as_dictionary()
            .and_then(|d| d.get("UIFileSharingEnabled"))
            .and_then(|v| v.as_boolean())
            != Some(true)
        {
            continue;
        }
        let mode = AfcMode::Documents(id);
        if let Ok(mut client) = connect_afc(&provider, &mode).await {
            client.list_dir("/Documents").await?;
            println!("House Arrest VendDocuments and ListDirectory passed.");
            return Ok(());
        }
    }
    Err("No accessible app advertised file sharing".into())
}

#[test]
fn chinese_glyphs_are_available_in_both_ui_families() {
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let _ = ctx.run(Default::default(), |ctx| {
        ctx.fonts_mut(|fonts| {
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                let id = egui::FontId::new(16.0, family);
                assert!(fonts.has_glyphs(&id, "简体中文繁體檔案相册傳輸，校验進度。"));
                let layout = fonts.layout_no_wrap("中文资料.zip".into(), id, egui::Color32::WHITE);
                assert!(layout.size().x > 40.0);
            }
        });
    });
}
#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses one trusted USB device and a new synthetic test folder"]
async fn chinese_filename_and_live_verification() -> std::result::Result<(), TransferError> {
    let devices = UsbmuxdConnection::default().await?.get_devices().await?;
    if devices.len() != 1
        || !matches!(
            devices[0].connection_type,
            idevice::usbmuxd::Connection::Usb
        )
    {
        return Err("Expected one USB device".into());
    }
    let provider = devices[0].to_provider(UsbmuxdAddr::default(), "afc-font-test");
    let mode = AfcMode::Root;
    let mut c = connect_afc(&provider, &mode).await?;
    let root = format!("/AFCTurbo-Test-{}", uuid::Uuid::new_v4());
    let tmp = tempfile::tempdir()?;
    let name = "相册資料-校验.bin";
    let local = tmp.path().join(name);
    let size = 32 * 1024 * 1024;
    fs::write(&local, vec![0x42u8; size])?;
    c.mk_dir(&root).await?;
    let result=async {
        let (tx,mut rx)=unbounded_channel();
        let options=Options{private_upload:false,..Options::default()};
        let transfer=run(&provider,&mode,vec![Job::Upload(local,root.clone())],options,&tx);
        tokio::pin!(transfer);
        let mut checks:Option<Checks>=None;
        let mut partial=None;
        let mut clock=tokio::time::interval(std::time::Duration::from_millis(10));
        loop {
            tokio::select!{
                r=&mut transfer=>{r?;break;}
                Some(msg)=rx.recv()=>{if let GuiCommands::Afc(GuiAfcCommands::Checks(registry))=msg {checks=Some(registry);}}
                _=clock.tick()=>{
                    if let Some((pass,_))=checks.as_ref().and_then(|r|r.current()){
                        let n=pass.bytes();
                        if pass.name==name && pass.phase=="设备回读校验" && pass.total==size as u64 && n>0 && n<pass.total {partial=Some(n);}
                    }
                }
            }
        }
        if !c.list_dir(&root).await?.iter().any(|n|n==name){return Err("Chinese filename did not round trip".into());}
        let n=partial.ok_or("No intermediate remote verification progress observed")?;
        println!("Intermediate verification sample: {n} / {size} bytes; Chinese name round trip OK.");
        Ok::<(),TransferError>(())
    }.await;
    c.remove_all(&root).await?;
    result
}
