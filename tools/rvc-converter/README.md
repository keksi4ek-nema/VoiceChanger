# VoIceChange Manager — Этап 4.1 (`tools/rvc-converter`)

Локальный инструмент для одноразовой конвертации обученных моделей RVC (`.pth` + `.index`) в формат, готовый для быстрого нативного инференса в Rust (`rvc-engine` на `ort` + DirectML):

- **`.pth` → `.onnx` + `.meta.json`**: автоопределение RVC v1 (256) / v2 (768), F0 / non-F0, частоты (32k / 40k / 48k), склейка `weight_norm`, динамическая длина аудиочанка (проверяется на двух разных длинах через `onnxruntime`).
- **`.index` → `.vcidx`**: извлечение векторов и центроидов IVF-кластеров из FAISS в компактный бинарный `float16`-формат (в 2 раза легче исходного `.index`, читается в Rust без C++/FAISS).
- **Базовые модели (`download_base.py`)**: подготовка общих `models/base/vec-768-layer-12.onnx` (ContentVec v2) и `models/base/rmvpe.onnx` (F0-детектор).

Всё ставится в изолированный `tools/rvc-converter/venv` — системный Python остаётся чистым.

---

## Шаг 1. Распаковка и установка изолированного `venv`

Распакуй архив прямо в корень проекта `voicechange-apo-stage2`, чтобы появилась папка `tools/rvc-converter/`.

В Git Bash из корня проекта выполни:
```bash
bash tools/rvc-converter/setup_venv.sh
```
*(Скрипт создаст `tools/rvc-converter/venv` и установит CPU-only PyTorch, `onnx`, `onnxruntime`, `faiss-cpu`, `transformers`, `pyyaml`).*

---

## Шаг 2. Подготовка общих базовых моделей (делается один раз)

```bash
./tools/rvc-converter/venv/Scripts/python.exe tools/rvc-converter/download_base.py
```

Скрипт создаст в корне проекта папку `models/base/` и положит туда:
- `models/base/vec-768-layer-12.onnx` (экспортируется напрямую из официального ContentVec `lengyue233/content-vec-best` без `fairseq`);
- `models/base/rmvpe.onnx` (скачивается с `lj1995/VoiceConversionWebUI` и проверяется через `onnxruntime`).

*(Если у тебя есть старые модели RVC v1 на 256 каналов, добавь флаг `--with-v1` — дополнительно соберётся `vec-256-layer-9.onnx`.)*

---

## Шаг 3. Конвертация твоего голоса (`.pth` + `.index`)

```bash
./tools/rvc-converter/venv/Scripts/python.exe tools/rvc-converter/convert.py \
  --pth "C:/путь/к/модели.pth" \
  --index "C:/путь/к/индексу.index" \
  --id "my_voice" \
  --name "Мой голос" \
  --pitch 0 \
  --register
```

Параметры:
- `--pth` *(обязательно)* — путь к `.pth` модели RVC v1/v2.
- `--index` *(опционально)* — путь к `.index` файлу FAISS (создаст `.vcidx`).
- `--id` *(опционально)* — латинский идентификатор (по умолчанию берётся из имени `.pth`).
- `--name` *(опционально)* — отображаемое имя голоса в меню и трее.
- `--pitch` *(опционально, по умолчанию `0`)* — сдвиг тона в полутонах (`+12` мужской→женский, `-12` женский→мужской).
- `--register` — автоматически добавит голос в `config/voices.yaml`.

Готовые файлы сохранятся в `models/voices/<id>.onnx`, `models/voices/<id>.meta.json` и `models/voices/<id>.vcidx`.
