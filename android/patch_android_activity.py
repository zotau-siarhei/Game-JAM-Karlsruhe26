"""Правит копию android-activity под игру.

Фильтр ввода `input::set_input_filter`: очередь ввода читает только winit и превращает события джойстика
в касания, теряя правый стик и курки. Фильтр получает событие первым, и то, что он забрал, до winit не доходит.

`onDestroy` без вечного ожидания: поток интерфейса ждёт, пока нативный поток выйдет из `android_main`, а
winit 0.30 по `Destroy` из цикла не выходит — поток интерфейса висел бы до ANR (система уничтожает
активность в фоне, «Не сохранять действия»). Не вышел за 2 с — процесс завершается, как при второй
активности в живом процессе (`main.rs`): система откроет игру заново.

Запускает scripts/build-android.sh: `patch_android_activity.py <каталог копии>`.
"""
import pathlib
import sys

root = pathlib.Path(sys.argv[1]) / "src"

path = root / "input.rs"
text = path.read_text(encoding="utf-8")
text += """
static INPUT_FILTER: std::sync::OnceLock<fn(&InputEvent<'_>) -> bool> = std::sync::OnceLock::new();

/// Sets a filter that sees every input event first; events it returns `true` for are consumed.
pub fn set_input_filter(filter: fn(&InputEvent<'_>) -> bool) {
    let _ = INPUT_FILTER.set(filter);
}

pub(crate) fn input_filtered(event: &InputEvent<'_>) -> bool {
    INPUT_FILTER.get().is_some_and(|filter| filter(event))
}
"""
path.write_text(text, encoding="utf-8")

path = root / "native_activity" / "mod.rs"
text = path.read_text(encoding="utf-8")
old = "std::panic::catch_unwind(AssertUnwindSafe(|| callback(&event)));"
new = """std::panic::catch_unwind(AssertUnwindSafe(|| {
                    if crate::input::input_filtered(&event) {
                        InputStatus::Handled
                    } else {
                        callback(&event)
                    }
                }));"""
if text.count(old) != 1:
    sys.exit("android-activity: место для фильтра ввода не найдено")
path.write_text(text.replace(old, new), encoding="utf-8")

path = root / "native_activity" / "glue.rs"
text = path.read_text(encoding="utf-8")
old = """            guard.write_cmd(AppCmd::Destroy);
            while guard.thread_state != NativeThreadState::Stopped {
                guard = self.cond.wait(guard).unwrap();
            }"""
new = """            guard.write_cmd(AppCmd::Destroy);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while guard.thread_state != NativeThreadState::Stopped {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    log::warn!("onDestroy: android_main did not return, exiting the process");
                    libc::_exit(0);
                }
                guard = self.cond.wait_timeout(guard, left).unwrap().0;
            }"""
if text.count(old) != 1:
    sys.exit("android-activity: ожидание в notify_destroyed не найдено")
path.write_text(text.replace(old, new), encoding="utf-8")
