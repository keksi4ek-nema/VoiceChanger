use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Самопроверка микрофона («Проверить свой голос»):
/// напрямую слушает виртуальный микрофон `CABLE Output` (или активный микрофон)
/// через WASAPI и плавно воспроизводит в наушники без пропусков пакетов и щелчков.
pub struct SelfMonitor {
    running: Arc<AtomicBool>,
    level_db: Arc<AtomicU32>,
    worker: Option<JoinHandle<()>>,
}

impl SelfMonitor {
    pub fn start() -> Result<Self, String> {
        #[cfg(windows)]
        {
            let cable_pair = vc_core::find_vbcable_endpoints();
            let render_id = vc_core::get_default_render_id().ok_or_else(|| {
                "Не найдены наушники или динамики для прослушивания.".to_string()
            })?;

            // Защита от бесконечной акустической петли: нельзя выводить мониторинг в CABLE Input
            if let Some((ref cable_in, _)) = cable_pair {
                if render_id == cable_in.id {
                    return Err(
                        "Устройство вывода Windows стоит на CABLE Input — переключите звук Windows на ваши наушники, чтобы избежать эха."
                            .to_string(),
                    );
                }
            }

            // Слушаем именно CABLE Output (чтобы всегда слышать обработанный голос, даже если автопереключение выключено)
            let capture_id = cable_pair
                .as_ref()
                .map(|(_, cout)| cout.id.clone())
                .or_else(vc_core::get_default_capture_id)
                .ok_or_else(|| {
                    "Не найден микрофон для прослушивания. Проверьте подключение микрофона."
                        .to_string()
                })?;

            let running = Arc::new(AtomicBool::new(true));
            let level_db = Arc::new(AtomicU32::new((-90.0f32).to_bits()));
            let run_flag = Arc::clone(&running);
            let lvl = Arc::clone(&level_db);
            let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();

            let worker = thread::Builder::new()
                .name("vc-self-monitor".to_string())
                .spawn(move || {
                    let mut cap = match vc_core::wasapi::WasapiCapture::open(&capture_id) {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = init_tx.send(Err(format!(
                                "Не удалось открыть микрофон для проверки: {}",
                                e
                            )));
                            return;
                        }
                    };
                    let mut ren = match vc_core::wasapi::WasapiRender::open(&render_id) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = init_tx.send(Err(format!(
                                "Не удалось открыть наушники для проверки: {}",
                                e
                            )));
                            return;
                        }
                    };
                    let _ = init_tx.send(Ok(()));

                    let mut buf: Vec<f32> = Vec::with_capacity(2048);
                    let mut smooth_db = -90.0f32;
                    while run_flag.load(Ordering::Acquire) {
                        buf.clear();
                        match cap.read_into(&mut buf) {
                            Ok(n) if n > 0 => {
                                let mut sq = 0.0f32;
                                for &s in &buf {
                                    sq += s * s;
                                }
                                let rms = (sq / (n as f32)).sqrt();
                                let db = if rms < 3.2e-5 {
                                    -90.0
                                } else {
                                    (20.0 * rms.log10()).clamp(-90.0, 0.0)
                                };
                                smooth_db = if db > smooth_db {
                                    0.7 * db + 0.3 * smooth_db
                                } else {
                                    0.2 * db + 0.8 * smooth_db
                                };
                                lvl.store(smooth_db.to_bits(), Ordering::Relaxed);

                                if ren.write_samples(&buf).is_err() {
                                    if let Ok(new_r) = vc_core::wasapi::WasapiRender::open(&render_id)
                                    {
                                        ren = new_r;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            Ok(_) => {
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => {
                                thread::sleep(Duration::from_millis(15));
                            }
                        }
                    }
                })
                .map_err(|e| format!("Не удалось запустить проверку голоса: {}", e))?;

            match init_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(Self {
                    running,
                    level_db,
                    worker: Some(worker),
                }),
                Ok(Err(err)) => {
                    running.store(false, Ordering::Release);
                    let _ = worker.join();
                    Err(err)
                }
                Err(_) => {
                    running.store(false, Ordering::Release);
                    let _ = worker.join();
                    Err("Не удалось открыть микрофон или наушники.".to_string())
                }
            }
        }

        #[cfg(not(windows))]
        {
            Err("Проверка голоса доступна только на Windows.".to_string())
        }
    }

    pub fn level_db(&self) -> f32 {
        f32::from_bits(self.level_db.load(Ordering::Relaxed))
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SelfMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}
