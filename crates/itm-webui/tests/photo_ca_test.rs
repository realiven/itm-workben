//! 照片内容寻址验证：SHA-256 存 blob、同内容去重、改名后内容仍可定位、删除移索引。

use itm_webui::photo_store;
use std::path::PathBuf;

fn tmp(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("photo-ca-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("blobs")).unwrap();
    std::fs::create_dir_all(root.join("photos")).unwrap();
    root
}

#[test]
fn content_addressed_roundtrip_and_dedup() {
    let root = tmp("roundtrip");
    let blobs = itm_sync::blob::BlobStore::new(&root.join("blobs")).unwrap();
    let dir = root.join("photos").join("p").join("2026-12").join("b");
    let bytes = b"fake-jpeg-content";

    // 上传两张内容相同、文件名不同的照片
    let h1 = photo_store::store_photo(&blobs, &dir, "a.jpg", bytes).unwrap();
    let h2 = photo_store::store_photo(&blobs, &dir, "b.jpg", bytes).unwrap();
    assert_eq!(h1, h2, "同内容必须得到同一哈希（去重）");
    assert!(blobs.has(&h1), "内容应落 blob");

    // 哈希应是 64 位 hex（SHA-256）
    assert_eq!(h1.len(), 64);
    assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));

    // 索引里有两条映射
    let idx = photo_store::hashes_in(&dir);
    assert_eq!(idx.len(), 2);
    assert_eq!(idx.get("a.jpg"), Some(&h1));

    // 读取：按文件名索引转到 blob
    assert_eq!(photo_store::read_photo(&blobs, &dir, "a.jpg"), Some(bytes.to_vec()));

    // 改名模拟：把文件名文件改名，但索引里的哈希仍在 -> 按旧名仍能读到内容
    std::fs::rename(dir.join("a.jpg"), dir.join("renamed.jpg")).unwrap();
    assert_eq!(photo_store::read_photo(&blobs, &dir, "a.jpg"), Some(bytes.to_vec()),
        "改名后按旧索引名仍能从 blob 读到内容");

    // 删除：移除文件名文件与索引项
    photo_store::delete_photo(&dir, "a.jpg").unwrap();
    assert!(!dir.join("a.jpg").exists());
    assert!(!photo_store::hashes_in(&dir).contains_key("a.jpg"));
    // blob 仍保留（共享内容不被误删）
    assert!(blobs.has(&h1), "删除一个引用不应删掉共享 blob");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn legacy_file_without_index_still_readable() {
    let root = tmp("legacy");
    let blobs = itm_sync::blob::BlobStore::new(&root.join("blobs")).unwrap();
    let dir = root.join("photos").join("legacy");
    std::fs::create_dir_all(&dir).unwrap();
    // 旧数据：只有文件名文件，没有索引
    std::fs::write(dir.join("old.jpg"), b"old-bytes").unwrap();
    assert_eq!(photo_store::read_photo(&blobs, &dir, "old.jpg"), Some(b"old-bytes".to_vec()),
        "无索引的旧照片应回退直接读文件");
    let _ = std::fs::remove_dir_all(&root);
}
