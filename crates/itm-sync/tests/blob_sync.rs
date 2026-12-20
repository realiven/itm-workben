//! 内容寻址对象的分块传输：端到端校验 + 大文件吞吐基准。

use itm_sync::blob::{BlobStore, CHUNK_SIZE};
use itm_sync::identity::DeviceIdentity;
use itm_sync::protocol::Message;
use itm_sync::replica::fetch_blob;
use itm_sync::transport::Connection;
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::time::Instant;

fn tmp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("blob-sync-")
        .tempdir_in(base)
        .unwrap()
}

#[test]
fn blob_chunks_transfer_and_verify() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let source = BlobStore::new(&dir.path().join("src")).unwrap();
    let dest = BlobStore::new(&dir.path().join("dst")).unwrap();
    let data = vec![0xABu8; 2 * CHUNK_SIZE + 777];
    let meta = source.put_bytes(&data).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let chunks = meta.chunks;

    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, None).unwrap();
        loop {
            match conn.recv().unwrap() {
                Message::BlobWant { hash, chunk } => {
                    let text = itm_sync::blob::hex(&hash);
                    let data = source.read_chunk(&text, chunk as u64).unwrap();
                    conn.send(&Message::BlobChunk { hash, chunk, data })
                        .unwrap();
                }
                Message::Bye => break,
                _ => {}
            }
        }
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, None).unwrap();
    let size = fetch_blob(&dest, &mut conn, &meta.hash, chunks).unwrap();
    conn.send(&Message::Bye).unwrap();
    server.join().unwrap();

    assert_eq!(size, data.len() as u64);
    assert_eq!(dest.read_all(&meta.hash).unwrap(), data);
    assert!(dest.verify(&meta.hash).unwrap());
}

/// 624 MB 首传基准（设计出口：< 30s）。用 release 模式运行：
/// `cargo test -p itm-sync --release --offline --test blob_sync -- --ignored --nocapture`
#[test]
#[ignore = "624MB 吞吐基准，手动在 release 下运行"]
fn first_transfer_624mb_under_30s() {
    let dir = tmp();
    let id_a = DeviceIdentity::generate().unwrap();
    let id_b = DeviceIdentity::generate().unwrap();
    let source = BlobStore::new(&dir.path().join("src")).unwrap();
    let dest = BlobStore::new(&dir.path().join("dst")).unwrap();

    let payload = dir.path().join("payload.bin");
    let blocks = 624usize;
    {
        let mut file = std::fs::File::create(&payload).unwrap();
        let mut block = vec![0x5Au8; CHUNK_SIZE];
        for i in 0..blocks {
            block[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            file.write_all(&block).unwrap();
        }
        file.sync_all().unwrap();
    }
    let meta = source.put_file(&payload).unwrap();
    assert_eq!(meta.size, (blocks * CHUNK_SIZE) as u64);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let b_keys = id_b.keys.clone();
    let chunks = meta.chunks;

    let server = std::thread::spawn(move || {
        let mut conn = Connection::accept(&listener, &b_keys, None).unwrap();
        loop {
            match conn.recv().unwrap() {
                Message::BlobWant { hash, chunk } => {
                    let text = itm_sync::blob::hex(&hash);
                    let data = source.read_chunk(&text, chunk as u64).unwrap();
                    conn.send(&Message::BlobChunk { hash, chunk, data })
                        .unwrap();
                }
                Message::Bye => break,
                _ => {}
            }
        }
    });

    let mut conn = Connection::connect(&addr, &id_a.keys, None).unwrap();
    let start = Instant::now();
    let size = fetch_blob(&dest, &mut conn, &meta.hash, chunks).unwrap();
    let elapsed = start.elapsed();
    conn.send(&Message::Bye).unwrap();
    server.join().unwrap();

    let mb = size as f64 / (1024.0 * 1024.0);
    let secs = elapsed.as_secs_f64();
    println!("首传 {mb:.1} MB 用时 {secs:.2}s（{:.1} MB/s）", mb / secs);
    assert_eq!(size, meta.size);
    assert!(dest.verify(&meta.hash).unwrap());
    assert!(
        secs < 30.0,
        "624MB 首传 {secs:.2}s 超过 30s 预算（{:.1} MB/s）",
        mb / secs
    );
}