#!/usr/bin/env python3
"""Скачивает официальные Microsoft onnxruntime.dll (1.22.x с DirectML) и DirectML.dll с NuGet."""

import json
import shutil
import tempfile
import urllib.request
import zipfile
from pathlib import Path


def fetch_json(url: str) -> dict:
    with urllib.request.urlopen(url) as resp:
        return json.loads(resp.read().decode("utf-8"))


def pick_version(pkg_id: str, prefix: str | None = None) -> str:
    idx = fetch_json(f"https://api.nuget.org/v3-flatcontainer/{pkg_id}/index.json")
    versions = [v for v in idx["versions"] if "-" not in v]
    if prefix:
        matched = [v for v in versions if v.startswith(prefix)]
        if matched:
            return matched[-1]
    return versions[-1]


def download_and_extract(pkg_id: str, version: str, target_files: dict[str, Path], tmp_dir: Path) -> None:
    url = f"https://api.nuget.org/v3-flatcontainer/{pkg_id}/{version}/{pkg_id}.{version}.nupkg"
    nupkg = tmp_dir / f"{pkg_id}.{version}.nupkg"
    print(f"Скачиваем {pkg_id} {version} ...")
    urllib.request.urlretrieve(url, str(nupkg))

    with zipfile.ZipFile(nupkg, "r") as zf:
        names = {n.lower(): n for n in zf.namelist()}
        for inner_suffix, dest_path in target_files.items():
            matched = next((orig for low, orig in names.items() if low.endswith(inner_suffix.lower())), None)
            if not matched:
                raise RuntimeError(f"В пакете {pkg_id} не найден файл '*{inner_suffix}'")
            dest_path.parent.mkdir(parents=True, exist_ok=True)
            with zf.open(matched) as src, open(dest_path, "wb") as dst:
                shutil.copyfileobj(src, dst)
            print(f"  Извлечён: {dest_path} ({dest_path.stat().st_size / (1024 * 1024):.1f} МБ)")


def main() -> None:
    root = Path(__file__).resolve().parent.parent.parent
    ort_dir = root / "libs" / "ort"
    ort_dir.mkdir(parents=True, exist_ok=True)

    ort_ver = pick_version("microsoft.ml.onnxruntime.directml", prefix="1.22.")
    dml_ver = pick_version("microsoft.ai.directml")

    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        download_and_extract(
            "microsoft.ml.onnxruntime.directml",
            ort_ver,
            {"runtimes/win-x64/native/onnxruntime.dll": ort_dir / "onnxruntime.dll"},
            tmp,
        )
        download_and_extract(
            "microsoft.ai.directml",
            dml_ver,
            {"bin/x64-win/directml.dll": ort_dir / "DirectML.dll"},
            tmp,
        )

    # Дублируем рядом с release-бинарниками, чтобы Windows находила DLL при любом способе запуска.
    rel_dir = root / "target" / "release"
    rel_dir.mkdir(parents=True, exist_ok=True)
    for dll in ("onnxruntime.dll", "DirectML.dll"):
        shutil.copy2(ort_dir / dll, rel_dir / dll)

    print(f"\nГотово! ONNX Runtime DirectML {ort_ver} + DirectML {dml_ver} установлены в {ort_dir}")


if __name__ == "__main__":
    main()