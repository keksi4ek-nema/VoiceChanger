#!/usr/bin/env python3
"""Подготовка общих базовых ONNX-моделей (FP32 + FP16 для DirectML):
  1. models/base/vec-768-layer-12.onnx + .fp16.onnx (eager attention — быстрее на DirectML)
  2. models/base/rmvpe.onnx + .fp16.onnx
  3. (опционально --with-v1) models/base/vec-256-layer-9.onnx + .fp16.onnx
"""

import argparse
import hashlib
import inspect
import time
import urllib.request
from pathlib import Path
from typing import Any, Dict

import numpy as np
import onnxruntime as ort
import torch
from torch import nn
from transformers import HubertModel

from onnx_fp16 import convert_onnx_file_to_fp16

RMVPE_ONNX_URL = "https://huggingface.co/lj1995/VoiceConversionWebUI/resolve/main/rmvpe.onnx"
RMVPE_ONNX_SHA256 = "5370e71ac80af8b4b7c793d27efd51fd8bf962de3a7ede0766dac0befa3660fd"
CONTENTVEC_HF_REPO = "lengyue233/content-vec-best"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def find_project_root() -> Path:
    here = Path(__file__).resolve().parent
    if (here.parent.parent / "Cargo.toml").exists():
        return here.parent.parent
    return Path.cwd()


class ContentVecV2Wrapper(nn.Module):
    def __init__(self, hubert: HubertModel):
        super().__init__()
        self.hubert = hubert

    def forward(self, source: torch.Tensor) -> torch.Tensor:
        out = self.hubert(source)
        return out.last_hidden_state


class ContentVecV1Wrapper(nn.Module):
    def __init__(self, hubert: HubertModel, final_proj: nn.Linear):
        super().__init__()
        self.hubert = hubert
        self.final_proj = final_proj

    def forward(self, source: torch.Tensor) -> torch.Tensor:
        out = self.hubert(source, output_hidden_states=True)
        h9 = out.hidden_states[9]
        return self.final_proj(h9)


def export_contentvec(base_dir: Path, with_v1: bool = False, force: bool = False) -> None:
    v2_path = base_dir / "vec-768-layer-12.onnx"
    v1_path = base_dir / "vec-256-layer-9.onnx"

    need_v2 = force or not v2_path.exists()
    need_v1 = with_v1 and (force or not v1_path.exists())

    if need_v2 or need_v1:
        print(f"[ContentVec] Загружаем '{CONTENTVEC_HF_REPO}' (attn_implementation='eager')...")
        try:
            hubert = HubertModel.from_pretrained(CONTENTVEC_HF_REPO, attn_implementation="eager")
        except TypeError:
            hubert = HubertModel.from_pretrained(CONTENTVEC_HF_REPO)
        hubert.eval()

        dummy_audio = torch.randn(1, 10880, dtype=torch.float32)
        export_kwargs: Dict[str, Any] = {
            "input_names": ["source"],
            "output_names": ["embed"],
            "dynamic_axes": {"source": {1: "samples"}, "embed": {1: "frames"}},
            "do_constant_folding": True,
            "opset_version": 17,
        }
        if "dynamo" in inspect.signature(torch.onnx.export).parameters:
            export_kwargs["dynamo"] = False

        if need_v2:
            print(f"[ContentVec] Экспортируем RVC v2 -> {v2_path} ...")
            wrapper_v2 = ContentVecV2Wrapper(hubert).eval()
            with torch.no_grad():
                torch.onnx.export(wrapper_v2, dummy_audio, str(v2_path), **export_kwargs)
            verify_contentvec(v2_path, expected_dim=768)

        if need_v1:
            from huggingface_hub import hf_hub_download

            print(f"[ContentVec] Экспортируем RVC v1 -> {v1_path} ...")
            final_proj = nn.Linear(768, 256)
            weights_file = hf_hub_download(repo_id=CONTENTVEC_HF_REPO, filename="pytorch_model.bin")
            load_kwargs: Dict[str, Any] = {"map_location": "cpu"}
            if "weights_only" in inspect.signature(torch.load).parameters:
                load_kwargs["weights_only"] = True
            sd = torch.load(weights_file, **load_kwargs)
            final_proj.weight.data.copy_(sd["final_proj.weight"].float())
            final_proj.bias.data.copy_(sd["final_proj.bias"].float())

            wrapper_v1 = ContentVecV1Wrapper(hubert, final_proj).eval()
            with torch.no_grad():
                torch.onnx.export(wrapper_v1, dummy_audio, str(v1_path), **export_kwargs)
            verify_contentvec(v1_path, expected_dim=256)
    else:
        print(f"[ContentVec] Уже существует: {v2_path}")


def verify_contentvec(onnx_path: Path, expected_dim: int) -> None:
    sess = ort.InferenceSession(str(onnx_path), providers=["CPUExecutionProvider"])
    for n_samples in (8000, 10880):
        t0 = time.perf_counter()
        out = sess.run(["embed"], {"source": np.zeros((1, n_samples), dtype=np.float32)})[0]
        dt_ms = (time.perf_counter() - t0) * 1000.0
        assert out.shape[-1] == expected_dim
        assert np.isfinite(out).all()
        print(f"  [check] ContentVec {n_samples} сэмплов -> {tuple(out.shape)} | CPU={dt_ms:.1f} мс")


def download_rmvpe(
    base_dir: Path,
    url: str,
    expected_sha256: str | None = RMVPE_ONNX_SHA256,
    force: bool = False,
) -> None:
    rmvpe_path = base_dir / "rmvpe.onnx"
    if rmvpe_path.exists() and not force:
        print(f"[RMVPE] Уже существует: {rmvpe_path}")
    else:
        print(f"[RMVPE] Скачиваем {url} -> {rmvpe_path} ...")
        tmp_path = rmvpe_path.with_suffix(".onnx.part")

        def progress(block_num: int, block_size: int, total_size: int) -> None:
            if total_size > 0:
                pct = min(100.0, block_num * block_size * 100.0 / total_size)
                print(f"\r  Загрузка RMVPE: {pct:5.1f}%", end="", flush=True)

        urllib.request.urlretrieve(url, str(tmp_path), reporthook=progress)
        print()
        if expected_sha256:
            actual = sha256_file(tmp_path)
            if actual.lower() != expected_sha256.lower():
                tmp_path.unlink(missing_ok=True)
                raise RuntimeError(
                    f"Не совпал SHA-256 для rmvpe.onnx: ожидалось {expected_sha256}, получено {actual}"
                )
            print(f"  [SHA-256 OK] {actual}")
        tmp_path.replace(rmvpe_path)


def build_fp16_variants(base_dir: Path, force: bool = False) -> None:
    for stem in ("vec-768-layer-12", "vec-256-layer-9", "rmvpe"):
        src = base_dir / f"{stem}.onnx"
        dst = base_dir / f"{stem}.fp16.onnx"
        if not src.exists():
            continue
        if dst.exists() and not force:
            print(f"[FP16] Уже существует: {dst.name}")
            continue
        print(f"[FP16] Конвертируем {src.name} -> {dst.name} ...")
        convert_onnx_file_to_fp16(src, dst)
        print(
            f"       Готово: {dst.stat().st_size / (1024 * 1024):.1f} МБ "
            f"(было {src.stat().st_size / (1024 * 1024):.1f} МБ)"
        )


def main() -> None:
    parser = argparse.ArgumentParser(description="Подготовка базовых ONNX-моделей (FP32 + FP16)")
    parser.add_argument("--with-v1", action="store_true", help="Также собрать vec-256-layer-9.onnx")
    parser.add_argument("--skip-rmvpe", action="store_true", help="Не скачивать rmvpe.onnx")
    parser.add_argument("--fp16-only", action="store_true", help="Только пересобрать .fp16.onnx из существующих .onnx")
    parser.add_argument("--rmvpe-url", default=RMVPE_ONNX_URL, help="Ссылка на rmvpe.onnx")
    parser.add_argument("--rmvpe-sha256", default=RMVPE_ONNX_SHA256, help="Ожидаемый SHA-256 для rmvpe.onnx (пусто — пропустить)")
    parser.add_argument("--force", action="store_true", help="Пересоздать существующие файлы")
    args = parser.parse_args()

    project_root = find_project_root()
    base_dir = project_root / "models" / "base"
    base_dir.mkdir(parents=True, exist_ok=True)
    print(f"Папка базовых моделей: {base_dir}")

    if not args.fp16_only:
        export_contentvec(base_dir, with_v1=args.with_v1, force=args.force)
        if not args.skip_rmvpe:
            expected = args.rmvpe_sha256.strip() or None
            download_rmvpe(base_dir, url=args.rmvpe_url, expected_sha256=expected, force=args.force)

    build_fp16_variants(base_dir, force=args.force or args.fp16_only)
    print("\nБазовые модели (FP32 + FP16) готовы!")


if __name__ == "__main__":
    main()
