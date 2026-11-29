#!/usr/bin/env python3
"""Конвертер RVC .pth (+ опционально .index) в DirectML-оптимизированный .onnx (FP32 + FP16)
+ .meta.json + .vcidx для VoIceChange Manager.
"""

import argparse
import inspect
import json
import os
import re
import sys
import time
from pathlib import Path
from typing import Any, Dict, Optional, Tuple

import numpy as np
import onnxruntime as ort
import torch
import yaml

from onnx_fp16 import convert_onnx_file_to_fp16
from rvc_onnx_arch import RvcSynthesizerOnnx
from vcidx import convert_faiss_index_to_vcidx, read_vcidx


def find_project_root() -> Path:
    here = Path(__file__).resolve().parent
    if (here.parent.parent / "Cargo.toml").exists():
        return here.parent.parent
    return Path.cwd()


def slugify_id(raw: str) -> str:
    s = re.sub(r"[^a-zA-Z0-9_-]+", "_", raw.strip().lower()).strip("_")
    return s or "rvc_voice"


def parse_sample_rate(raw_sr: Any) -> int:
    if isinstance(raw_sr, (int, float)):
        val = int(raw_sr)
        return val if val >= 8000 else val * 1000
    s = str(raw_sr).strip().lower()
    if s.endswith("k"):
        return int(float(s[:-1]) * 1000)
    return int(s)


def load_checkpoint(pth_path: Path) -> Tuple[Dict[str, Any], Dict[str, torch.Tensor]]:
    load_kwargs: Dict[str, Any] = {"map_location": "cpu"}
    supports_weights_only = "weights_only" in inspect.signature(torch.load).parameters

    # .pth — это pickle: небезопасная загрузка чужого файла может выполнить произвольный код.
    # По умолчанию разрешён ТОЛЬКО безопасный режим (weights_only=True).
    # Полный pickle включается лишь по явному подтверждению пользователя (VC_ALLOW_UNSAFE_PICKLE=1).
    allow_unsafe = os.environ.get("VC_ALLOW_UNSAFE_PICKLE", "").strip() == "1"
    cpt = None
    if supports_weights_only:
        try:
            cpt = torch.load(str(pth_path), weights_only=True, **load_kwargs)
        except Exception as safe_err:
            if not allow_unsafe:
                raise RuntimeError(
                    "Безопасная загрузка .pth (weights_only=True) отклонила файл: "
                    "внутри есть нестандартные Python-объекты, которые могут выполнять произвольный код. "
                    "Если вы полностью доверяете источнику этого файла, отметьте галочку "
                    "«Разрешить загрузку старых чекпоинтов (pickle)» в окне добавления голоса "
                    "(или задайте переменную окружения VC_ALLOW_UNSAFE_PICKLE=1)."
                ) from safe_err
            print(
                "ВНИМАНИЕ: пользователь явно разрешил небезопасную загрузку (weights_only=False). "
                "Конвертируйте только модели из доверенных источников!",
                file=sys.stderr,
            )
            cpt = torch.load(str(pth_path), weights_only=False, **load_kwargs)
    else:
        if not allow_unsafe:
            raise RuntimeError(
                "Установленная версия PyTorch не поддерживает безопасный режим weights_only=True. "
                "Обновите torch до >=2.2.2 или явно разрешите небезопасную загрузку (VC_ALLOW_UNSAFE_PICKLE=1)."
            )
        cpt = torch.load(str(pth_path), **load_kwargs)
    if not isinstance(cpt, dict):
        raise ValueError(f"Некорректный формат чекпоинта: {pth_path}")

    if "weight" in cpt and "config" in cpt:
        return cpt, cpt["weight"]

    raise ValueError(
        "Чекпоинт не содержит ключей 'weight' и 'config'. "
        "Используй финальный .pth файл голоса RVC."
    )


def build_model_from_checkpoint(
    cpt: Dict[str, Any], weight: Dict[str, torch.Tensor]
) -> Tuple[RvcSynthesizerOnnx, Dict[str, Any]]:
    cfg = list(cpt["config"])
    if len(cfg) < 18:
        raise ValueError(f"Ожидалось 18 параметров в cpt['config'], найдено {len(cfg)}")

    phone_dim = int(weight["enc_p.emb_phone.weight"].shape[1])
    version = "v2" if phone_dim == 768 else "v1"
    has_f0 = ("enc_p.emb_pitch.weight" in weight) or bool(cpt.get("f0", 1))
    spk_embed_dim = int(weight["emb_g.weight"].shape[0])
    gin_channels = int(weight["emb_g.weight"].shape[1])
    sr = parse_sample_rate(cpt.get("sr", cfg[17]))
    conv_post_bias = "dec.conv_post.bias" in weight

    model = RvcSynthesizerOnnx(
        phone_dim=phone_dim,
        inter_channels=int(cfg[2]),
        hidden_channels=int(cfg[3]),
        filter_channels=int(cfg[4]),
        n_heads=int(cfg[5]),
        n_layers=int(cfg[6]),
        kernel_size=int(cfg[7]),
        p_dropout=0.0,
        resblock=str(cfg[9]),
        resblock_kernel_sizes=list(cfg[10]),
        resblock_dilation_sizes=list(cfg[11]),
        upsample_rates=list(cfg[12]),
        upsample_initial_channel=int(cfg[13]),
        upsample_kernel_sizes=list(cfg[14]),
        spk_embed_dim=spk_embed_dim,
        gin_channels=gin_channels,
        sr=sr,
        has_f0=has_f0,
        conv_post_bias=conv_post_bias,
    )

    clean_weight = {
        k: v.float() if isinstance(v, torch.Tensor) and v.is_floating_point() else v
        for k, v in weight.items()
        if not k.startswith("enc_q.")
    }

    missing, unexpected = model.load_state_dict(clean_weight, strict=False)
    if missing:
        raise RuntimeError(f"Отсутствуют обязательные веса модели: {missing[:10]}")
    if unexpected:
        print(f"  [info] Пропущены лишние тренировочные веса ({len(unexpected)} шт.): {unexpected[:5]}")

    model.eval()
    model.remove_weight_norm()

    meta = {
        "graph_format": "dml_v2",
        "external_har": has_f0,
        "version": version,
        "phone_dim": phone_dim,
        "has_f0": has_f0,
        "sample_rate": sr,
        "hop_length": model.hop_length,
        "inter_channels": model.inter_channels,
        "n_speakers": spk_embed_dim,
        "encoder_model": "vec-768-layer-12.onnx" if version == "v2" else "vec-256-layer-9.onnx",
        "rnd_scaled_inside_model": True,
    }
    return model, meta


def export_to_onnx(
    model: RvcSynthesizerOnnx, meta: Dict[str, Any], onnx_path: Path, opset: int = 17
) -> None:
    onnx_path.parent.mkdir(parents=True, exist_ok=True)
    t_dummy = 64
    hop = int(meta["hop_length"])
    phone = torch.randn(1, t_dummy, meta["phone_dim"], dtype=torch.float32)
    ds = torch.tensor([0], dtype=torch.int64)
    rnd = torch.randn(1, meta["inter_channels"], t_dummy, dtype=torch.float32)

    if meta["has_f0"]:
        pitch = torch.randint(1, 255, (1, t_dummy), dtype=torch.int64)
        har = torch.randn(1, t_dummy * hop, 1, dtype=torch.float32) * 0.1
        dummy_inputs = (phone, pitch, har, ds, rnd)
        input_names = ["phone", "pitch", "har", "ds", "rnd"]
        dynamic_axes = {
            "phone": {1: "frames"},
            "pitch": {1: "frames"},
            "har": {1: "samples"},
            "rnd": {2: "frames"},
            "audio": {2: "samples"},
        }
    else:
        dummy_inputs = (phone, ds, rnd)
        input_names = ["phone", "ds", "rnd"]
        dynamic_axes = {
            "phone": {1: "frames"},
            "rnd": {2: "frames"},
            "audio": {2: "samples"},
        }

    export_kwargs: Dict[str, Any] = {
        "input_names": input_names,
        "output_names": ["audio"],
        "dynamic_axes": dynamic_axes,
        "do_constant_folding": True,
        "opset_version": opset,
    }
    if "dynamo" in inspect.signature(torch.onnx.export).parameters:
        export_kwargs["dynamo"] = False

    with torch.no_grad():
        torch.onnx.export(model, dummy_inputs, str(onnx_path), **export_kwargs)


def validate_onnx(onnx_path: Path, meta: Dict[str, Any]) -> None:
    sess = ort.InferenceSession(str(onnx_path), providers=["CPUExecutionProvider"])
    print("  [check] Входы ONNX:", [(i.name, i.shape, i.type) for i in sess.get_inputs()])
    print("  [check] Выходы ONNX:", [(o.name, o.shape, o.type) for o in sess.get_outputs()])

    hop = int(meta["hop_length"])
    for t_test in (37, 100):
        feeds: Dict[str, np.ndarray] = {
            "phone": np.random.randn(1, t_test, meta["phone_dim"]).astype(np.float32),
            "ds": np.array([0], dtype=np.int64),
            "rnd": np.random.randn(1, meta["inter_channels"], t_test).astype(np.float32),
        }
        if meta["has_f0"]:
            feeds["pitch"] = np.full((1, t_test), 120, dtype=np.int64)
            feeds["har"] = (np.random.randn(1, t_test * hop, 1) * 0.1).astype(np.float32)

        t0 = time.perf_counter()
        out = sess.run(["audio"], feeds)[0]
        dt_ms = (time.perf_counter() - t0) * 1000.0

        expected_samples = t_test * hop
        if out.shape[-1] != expected_samples:
            raise RuntimeError(
                f"Неожиданная длина выхода при T={t_test}: {out.shape}, ожидалось {expected_samples}"
            )
        if not np.isfinite(out).all():
            raise RuntimeError(f"Обнаружены NaN/Inf на выходе ONNX при T={t_test}!")
        print(
            f"  [check] T={t_test:3d} кадров -> audio={tuple(out.shape)} "
            f"(min={out.min():.3f}, max={out.max():.3f}) | CPU={dt_ms:.1f} мс"
        )


def register_in_voices_yaml(
    project_root: Path,
    voice_id: str,
    voice_name: str,
    onnx_rel: str,
    vcidx_rel: Optional[str],
    pitch_semitones: int,
    gain_db: float,
    index_rate: float,
    meta: Dict[str, Any],
) -> Path:
    voices_yaml = project_root / "config" / "voices.yaml"
    voices_yaml.parent.mkdir(parents=True, exist_ok=True)

    if voices_yaml.exists():
        with open(voices_yaml, "r", encoding="utf-8") as f:
            data = yaml.safe_load(f) or {}
    else:
        data = {}

    voices = data.get("voices")
    if not isinstance(voices, list):
        voices = []

    entry = {
        "id": voice_id,
        "name": voice_name,
        "icon_path": None,
        "gain_db": float(gain_db),
        "engine": {
            "type": "rvc_onnx",
            "model_path": onnx_rel,
            "index_path": vcidx_rel,
            "pitch_semitones": int(pitch_semitones),
            "index_rate": float(index_rate if vcidx_rel else 0.0),
            "protect": 0.33,
            "sample_rate": int(meta["sample_rate"]),
            "version": meta["version"],
            "has_f0": bool(meta["has_f0"]),
        },
    }

    updated = False
    for i, existing in enumerate(voices):
        if isinstance(existing, dict) and existing.get("id") == voice_id:
            if existing.get("icon_path"):
                entry["icon_path"] = existing["icon_path"]
            voices[i] = entry
            updated = True
            break
    if not updated:
        voices.append(entry)

    data["voices"] = voices
    with open(voices_yaml, "w", encoding="utf-8") as f:
        yaml.safe_dump(data, f, allow_unicode=True, sort_keys=False)

    return voices_yaml


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Конвертер RVC .pth (+ .index) в DirectML-оптимизированный .onnx (FP32 + FP16) + .vcidx"
    )
    parser.add_argument("--pth", required=True, help="Путь к файлу модели RVC (.pth)")
    parser.add_argument("--index", default=None, help="Путь к файлу FAISS индекса (.index), опционально")
    parser.add_argument("--id", default=None, help="Идентификатор голоса (латиницей)")
    parser.add_argument("--name", default=None, help="Отображаемое имя голоса")
    parser.add_argument("--pitch", type=int, default=0, help="Сдвиг тона в полутонах (-12..+12)")
    parser.add_argument("--gain-db", type=float, default=0.0, help="Коррекция громкости в дБ")
    parser.add_argument("--index-rate", type=float, default=0.5, help="Вес индекса .vcidx (0.0..1.0)")
    parser.add_argument("--out-dir", default=None, help="Папка вывода (по умолчанию models/voices)")
    parser.add_argument("--fp16", action="store_true", help="Создать FP16 версию для GPU (включено по умолчанию)")
    parser.add_argument("--no-fp16", action="store_true", help="Не создавать FP16 версию для GPU")
    parser.add_argument("--register", action="store_true", help="Автоматически добавить голос в config/voices.yaml")
    args = parser.parse_args()

    project_root = find_project_root()
    pth_path = Path(args.pth).resolve()
    if not pth_path.exists():
        raise FileNotFoundError(f"Файл модели не найден: {pth_path}")

    voice_id = slugify_id(args.id or pth_path.stem)
    voice_name = args.name or pth_path.stem
    out_dir = Path(args.out_dir).resolve() if args.out_dir else (project_root / "models" / "voices")
    out_dir.mkdir(parents=True, exist_ok=True)

    onnx_path = out_dir / f"{voice_id}.onnx"
    fp16_path = out_dir / f"{voice_id}.fp16.onnx"
    meta_path = out_dir / f"{voice_id}.meta.json"

    print(f"[1/5] Читаем чекпоинт: {pth_path}")
    cpt, weight = load_checkpoint(pth_path)
    model, meta = build_model_from_checkpoint(cpt, weight)
    print(
        f"      Обнаружено: RVC {meta['version']} ({meta['phone_dim']}-dim), "
        f"sr={meta['sample_rate']} Гц, f0={meta['has_f0']}, hop={meta['hop_length']}, "
        f"format=dml_v2 (без CPU-фолбэков DirectML)"
    )

    print(f"[2/5] Экспортируем ONNX FP32 -> {onnx_path} ...")
    export_to_onnx(model, meta, onnx_path)
    print(f"      Готово ({onnx_path.stat().st_size / (1024 * 1024):.1f} МБ).")

    print("[3/5] Проверяем ONNX FP32 на динамических длинах...")
    validate_onnx(onnx_path, meta)

    if not args.no_fp16:
        print(f"[4/5] Создаём FP16-версию для DirectML GPU -> {fp16_path} ...")
        convert_onnx_file_to_fp16(onnx_path, fp16_path)
        meta["fp16_file"] = fp16_path.name
        print(f"      Готово ({fp16_path.stat().st_size / (1024 * 1024):.1f} МБ, onnx.checker OK).")
    else:
        print("[4/5] Экспорт FP16 пропущен (--no-fp16).")

    vcidx_rel: Optional[str] = None
    if args.index:
        index_path = Path(args.index).resolve()
        if not index_path.exists():
            raise FileNotFoundError(f"Файл индекса не найден: {index_path}")
        vcidx_path = out_dir / f"{voice_id}.vcidx"
        print(f"[5/5] Конвертируем FAISS индекс -> {vcidx_path} ...")
        info = convert_faiss_index_to_vcidx(index_path, vcidx_path)
        read_meta, _, _, _ = read_vcidx(vcidx_path)
        assert read_meta["n_vectors"] == info["n_vectors"]
        print(
            f"      Готово: {info['n_vectors']} векторов x {info['dim']}, "
            f"кластеров={info['n_clusters']}, размер={info['bytes'] / (1024 * 1024):.1f} МБ."
        )
        meta["index_file"] = vcidx_path.name
        try:
            vcidx_rel = vcidx_path.relative_to(project_root).as_posix()
        except ValueError:
            vcidx_rel = str(vcidx_path)
    else:
        existing_vcidx = out_dir / f"{voice_id}.vcidx"
        if existing_vcidx.exists():
            meta["index_file"] = existing_vcidx.name
            print(f"[5/5] Сохранён существующий индекс {existing_vcidx.name}.")
        else:
            print("[5/5] Индекс (.index) не указан — голос будет работать чисто на .onnx.")

    with open(meta_path, "w", encoding="utf-8") as f:
        json.dump(meta, f, ensure_ascii=False, indent=2)

    try:
        onnx_rel = onnx_path.relative_to(project_root).as_posix()
    except ValueError:
        onnx_rel = str(onnx_path)

    if args.register:
        yaml_path = register_in_voices_yaml(
            project_root=project_root,
            voice_id=voice_id,
            voice_name=voice_name,
            onnx_rel=onnx_rel,
            vcidx_rel=vcidx_rel,
            pitch_semitones=args.pitch,
            gain_db=args.gain_db,
            index_rate=args.index_rate,
            meta=meta,
        )
        print(f"\nГолос '{voice_id}' ({voice_name}) зарегистрирован в {yaml_path}")

    print("\nКонвертация успешно завершена!")


if __name__ == "__main__":
    main()
