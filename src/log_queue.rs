//! Лог без ожидания: строку в stderr пишет свой поток, а поток игры только кладёт её в очередь.
//!
//! Медленный вывод держал систему, которая писала строку, а с ней и весь кадр: btrfs, заполненный
//! на 98 %, задерживал `write()` в файл лога на 9–11 с (ядро ждёт место, `handle_reserve_ticket`),
//! основной поток ждал эту систему, рендер — основной, хост сетевой игры замолкал, и служба
//! отдавала роль хоста другому игроку. Теперь при полной очереди строки теряются, а их число
//! приходит следующей строкой. Перед выходом и при панике очередь дописывается ([`flush`]).

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

use bevy::platform::time::Instant;

use bevy::log::BoxedFmtLayer;
use bevy::log::tracing_subscriber::Layer;
use bevy::log::tracing_subscriber::fmt;
use bevy::prelude::App;

/// Сколько строк ждёт записи, пока новые не начнут теряться.
const CAPACITY: usize = 4096;

/// Сколько выход и паника ждут, пока очередь допишется.
const FLUSH_WAIT: Duration = Duration::from_secs(2);

enum Message {
    Line(Vec<u8>),
    /// Ответ — когда всё, что было в очереди раньше, записано.
    Flush(SyncSender<()>),
}

struct Queue {
    sender: SyncSender<Message>,
    lost: AtomicU64,
}

static QUEUE: OnceLock<Option<Queue>> = OnceLock::new();

/// Очередь и поток записи; `None`, если поток не запустился (тогда пишем сразу, как раньше).
fn queue() -> Option<&'static Queue> {
    QUEUE
        .get_or_init(|| {
            let (sender, receiver) = sync_channel(CAPACITY);
            std::thread::Builder::new().name("log-writer".into()).spawn(move || write_all(receiver)).ok()?;
            Some(Queue { sender, lost: AtomicU64::new(0) })
        })
        .as_ref()
}

fn write_all(receiver: Receiver<Message>) {
    let mut stderr = std::io::stderr();
    for message in receiver {
        match message {
            Message::Line(line) => {
                let _ = stderr.write_all(&line);
            }
            Message::Flush(done) => {
                let _ = stderr.flush();
                let _ = done.send(());
            }
        }
    }
}

/// Одна запись лога: `fmt` пишет её сюда целиком, в очередь она уходит при закрытии.
struct Entry(Vec<u8>);

impl Write for Entry {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        let line = std::mem::take(&mut self.0);
        if line.is_empty() {
            return;
        }
        let Some(queue) = queue() else {
            let _ = std::io::stderr().write_all(&line);
            return;
        };
        // Сначала сама строка, потом сводка о потерях: освободившееся место достаётся сообщению, а не
        // сводке, иначе при медленном выводе в лог шли бы одни сводки.
        match queue.sender.try_send(Message::Line(line)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                queue.lost.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Err(TrySendError::Disconnected(Message::Line(line))) => {
                let _ = std::io::stderr().write_all(&line);
                return;
            }
            Err(TrySendError::Disconnected(Message::Flush(_))) => return,
        }
        let lost = queue.lost.swap(0, Ordering::Relaxed);
        if lost > 0 {
            let note = format!("лог: очередь была полна, потеряно строк: {lost}\n").into_bytes();
            if queue.sender.try_send(Message::Line(note)).is_err() {
                queue.lost.fetch_add(lost, Ordering::Relaxed);
            }
        }
    }
}

/// Слой `fmt` для `LogPlugin::fmt_layer`: как по умолчанию у Bevy, но через очередь.
pub fn fmt_layer(_app: &mut App) -> Option<BoxedFmtLayer> {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        flush();
        previous(info);
    }));
    Some(fmt::Layer::default().with_writer(|| Entry(Vec::new())).boxed())
}

/// Ждёт (не дольше [`FLUSH_WAIT`] на место в очереди и столько же на запись), пока записано всё,
/// что уже в очереди.
pub fn flush() {
    let Some(queue) = QUEUE.get().and_then(Option::as_ref) else {
        return;
    };
    let (done, wait) = sync_channel(1);
    let mut message = Message::Flush(done);
    let deadline = Instant::now() + FLUSH_WAIT;
    loop {
        match queue.sender.try_send(message) {
            Ok(()) => break,
            Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                message = back;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return,
        }
    }
    let _ = wait.recv_timeout(FLUSH_WAIT);
}
