#!/usr/bin/env python3
"""Проставляет SHA-256 в catalog/voices_catalog.json по локальным копиям файлов релиза.

Использование:
    python tools/update_catalog_hashes.py <папка_с_файлами_релиза> [путь/к/voices_catalog.json]

Папка должна содержать файлы с теми же именами, что в URL каталога
(vec-768-layer-12.onnx, rmvpe.onnx, voice-*.zip, rvc-converter-addon-v1.zip ...).
Скрипт ничего не скачивает и не обращается к сети.
"""
import hashlib
import json
import sys
from pathlib import Path
from urllib.parse import urlparse


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def main() -> int:
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    files_dir = Path(sys.argv[1])
    cat_path = Path(sys.argv[2]) if len(sys.argv) > 2 else Path("catalog/voices_catalog.json")
    cat = json.loads(cat_path.read_text(encoding="utf-8-sig"))

    missing = []

    def fill(obj: dict, url_key: str, hash_key: str) -> None:
        url = obj.get(url_key)
        if not url:
            return
        name = Path(urlparse(url).path).name
        f = files_dir / name
        if f.is_file():
            obj[hash_key] = sha256_of(f)
            print(f"OK   {name}  {obj[hash_key]}")
        else:
            missing.append(name)
            print(f"----  {name}: файл не найден в {files_dir}")

    fill(cat, "converter_zip_url", "converter_zip_sha256")
    for b in cat.get("base_models", []):
        fill(b, "url", "sha256")
    for v in cat.get("voices", []):
        fill(v, "model_url", "sha256")
        fill(v, "index_url", "index_sha256")

    cat_path.write_text(json.dumps(cat, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    if missing:
        print(f"\nНе хватает файлов: {len(missing)}. Для них sha256 не обновлён.")
        return 1
    print("\nГотово. Когда все суммы проставлены, включите REQUIRE_CHECKSUMS в crates/vc-ui/src/addons.rs.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
