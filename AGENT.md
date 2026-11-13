# Правила разработки GPU-медиаплеера (Rust)

## Ключевые архитектурные инварианты (нарушать запрещено)

1. **Единый OpenGL-контекст (Underlay Compositing)**:
   - UI (Slint `backend-winit`, `renderer-femtovg`) и рендер (`libplacebo` через `pl_opengl`) работают в одном OpenGL ES 3.0 контексте.
   - В Slint корневое окно обязано иметь `background: transparent;`, чтобы Slint не затирал кадр, нарисованный на шаге `RenderingState::BeforeRendering`.
   - Любой вызов `libplacebo` внутри `BeforeRendering` обязан оборачиваться в `GlStateGuard` (сохранение и восстановление FBO, viewport, scissor, blend, active texture, texture bindings, VAO, shader program), чтобы не ломать состояние FemtoVG.
2. **Ленивая инициализация FFmpeg**:
   - При старте приложения и при открытии изображений или поддерживаемых `symphonia` аудиофайлов FFmpeg (`libav*`) НЕ должен инициализироваться и вызываться.
   - Вся работа с FFmpeg разрешена только после обращения к `OnceLock<FfmpegRuntime>`.
3. **Изоляция потоков**:
   - UI / Render Thread (главный поток) никогда не читает файлы с диска и не декодирует медиа.
   - Аудиоколлбэк `cpal` (real-time поток) строго **lock-free и zero-alloc**: никаких `Mutex`, `RwLock`, `Vec::push`, `Box`, каналов с аллокациями или системных вызовов — только чтение из SPSC ring buffer (`rtrb` / `ringbuf`) и атомики (`AtomicU64`).
4. **Кроссплатформенность**:
   - Единственный файл, в котором разрешены платформенные `#[cfg(target_os = ...)]` для логики декодирования — `src/media/hwaccel.rs`. Остальной код (UI, рендер, роутер, аудио) полностью кроссплатформенный.
5. **Безопасность FFI**:
   - Не угадывай точные C-сигнатуры `libplacebo`, `libass` и `libav*` по памяти — сверяйся с реальными сгенерированными биндингами (`target/.../out/bindings.rs`) или заголовочными файлами в системе.
   - Все C-указатели оборачивай в RAII-структуры с `Drop` и корректным порядком уничтожения (в частности, `pl_tex` -> `pl_renderer` -> `pl_opengl` -> `pl_log`).

## Рабочий цикл агента

- После каждого этапа обязательно выполняй `cargo check` и `cargo clippy` (или `cargo test`).
- Не оставляй `unwrap()` в горячих путях и обработчиках ошибок декодера — используй `anyhow` / `thiserror` и пробрасывай ошибки в UI.
