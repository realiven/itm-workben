# 用离线保管的 Ed25519 私钥给更新清单签名，输出 128 位十六进制签名。
# 用法：python scripts/sign_manifest.py <manifest.txt> <seed.key> <manifest.sig>
import sys
from pathlib import Path

try:
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
except ImportError:
    sys.stderr.write("缺少 Python 依赖 cryptography：pip install cryptography\n")
    sys.exit(2)


def main() -> int:
    if len(sys.argv) != 4:
        sys.stderr.write("用法：sign_manifest.py <manifest.txt> <seed.key> <manifest.sig>\n")
        return 2
    manifest_path, key_path, out_path = (Path(p) for p in sys.argv[1:4])
    seed_text = key_path.read_text(encoding="utf-8").strip()
    try:
        seed = bytes.fromhex(seed_text)
    except ValueError:
        sys.stderr.write("私钥文件不是十六进制\n")
        return 2
    if len(seed) != 32:
        sys.stderr.write("私钥必须是 32 字节种子（64 个十六进制字符）\n")
        return 2
    key = Ed25519PrivateKey.from_private_bytes(seed)
    signature = key.sign(manifest_path.read_bytes())
    out_path.write_text(signature.hex() + "\n", encoding="utf-8")
    sys.stdout.write(f"已签名 {manifest_path} -> {out_path}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
