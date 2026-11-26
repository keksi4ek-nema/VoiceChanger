# Сторонние компоненты и лицензионные уведомления (Third-Party Notices)

Исходный код **VoIceChange Manager** распространяется по лицензии **MIT** (см. файл `LICENSE`).
При работе приложение взаимодействует со сторонними библиотеками и компонентами, на которые распространяются их собственные лицензии.

---

## 1. VB-Audio Virtual Cable (VB-CABLE) — Windows

* **Правообладатель:** VB-Audio Software / Vincent Burel (© 2010–2026, All rights reserved).
* **Официальный сайт:** https://vb-audio.com/Cable/
* **Условия лицензирования и донат:** https://vb-audio.com/Services/licensing.htm
* **Тип лицензии:** Проприетарное ПО **Donationware** (бесплатно для личного использования; для коммерческого/корпоративного использования требуются лицензии VB-Audio).
* **Статус в VoIceChange:**
  * **VB-CABLE НЕ входит в состав репозитория и установочных архивов VoIceChange** и **НЕ распространяется под лицензией MIT**.
  * VoIceChange не является продуктом VB-Audio и не аффилирован с VB-Audio Software.
  * Установка выполняется исключительно по действию пользователя напрямую с официального сервера `download.vb-audio.com` или вручную с `vb-audio.com/Cable/`.

---

## 2. ONNX Runtime и Microsoft DirectML

* **ONNX Runtime** — Copyright (c) Microsoft Corporation, лицензия **MIT** (https://github.com/microsoft/onnxruntime).
* **Microsoft DirectML** — распространяется Microsoft в составе `Microsoft.AI.DirectML` (https://github.com/microsoft/DirectML).

---

## 3. Базовые нейросети RVC (опциональные модели)

* **ContentVec** (`vec-768-layer-12.onnx`) — лицензия **MIT** (https://github.com/auspicious3000/contentvec).
* **RMVPE** (`rmvpe.onnx`) — лицензия **MIT** (https://github.com/Dream-High/RMVPE).
* **Архитектура RVC** — лицензия **MIT** (https://github.com/RVC-Project/Retrieval-based-Voice-Conversion-WebUI).

---

## 4. Rust-зависимости (открытые лицензии)

* **eframe / egui**, **ort**, **serde / serde_json / serde_yaml**, **rustfft**, **image**, **tray-icon**, **global-hotkey**, **rfd**, **windows-rs** — MIT / Apache-2.0.
