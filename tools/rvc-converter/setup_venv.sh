#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VENV_DIR="${SCRIPT_DIR}/venv"

PYTHON_BIN=""
for candidate in python python3 py; do
    if command -v "$candidate" >/dev/null 2>&1; then
        if "$candidate" -c "import sys; assert sys.version_info >= (3, 9)" >/dev/null 2>&1; then
            PYTHON_BIN="$candidate"
            break
        fi
    fi
done

if [ -z "$PYTHON_BIN" ]; then
    echo "ОШИБКА: Не найден Python 3.9+ в PATH."
    exit 1
fi

echo "[1/4] Используем Python: $($PYTHON_BIN --version)"
if [ ! -d "$VENV_DIR" ]; then
    echo "[2/4] Создаём изолированный venv в ${VENV_DIR}..."
    "$PYTHON_BIN" -m venv "$VENV_DIR"
else
    echo "[2/4] Изолированный venv уже существует: ${VENV_DIR}"
fi

VENV_PY="${VENV_DIR}/Scripts/python.exe"
if [ ! -f "$VENV_PY" ]; then
    VENV_PY="${VENV_DIR}/bin/python"
fi

echo "[3/4] Устанавливаем CPU-only PyTorch (быстро и без тяжёлой CUDA)..."
"$VENV_PY" -m pip install --upgrade pip
"$VENV_PY" -m pip install torch --index-url https://download.pytorch.org/whl/cpu

echo "[4/4] Устанавливаем ONNX, ONNX Runtime, FAISS-CPU, Transformers и PyYAML..."
"$VENV_PY" -m pip install -r "${SCRIPT_DIR}/requirements.txt"

echo ""
echo "Готово! Виртуальное окружение настроено."
echo "Следующий шаг — подготовка базовых ONNX моделей (ContentVec + RMVPE):"
echo "  ./tools/rvc-converter/venv/Scripts/python.exe tools/rvc-converter/download_base.py"
