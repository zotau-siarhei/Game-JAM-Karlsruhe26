//! Имитация плохой сети в `NetLink`: задержка, джиттер, перестановка и потери пакетов этого
//! устройства. Значение — отладочное переопределение `net_sim` (`SPACE_GUARD_NET_SIM` на компьютере
//! и iOS, `adb shell setprop debug.spaceguard.net_sim bad` на Android): профиль `wifi | mobile | bad`
//! или `rtt,джиттер,потери` (мс, мс, %), например `120,30,1`. `0` или `off` — выключено.
//!
//! Имитация стоит на обоих направлениях этого устройства: исходящий и входящий пакет задерживается
//! на половину RTT ± джиттер и теряется с заданной долей. Поэтому RTT пары равен заданному, когда
//! имитация включена только у одного из игроков. Датаграммы с разной задержкой приходят не по
//! порядку — это и есть перестановка. Надёжный поток не теряет и не переставляет: потерянный пакет
//! приходит позже на время повтора (RTT), следующие ждут его.

use std::time::Duration;

/// RTT и джиттер имитации не больше, мс.
const MAX_DELAY_MS: f32 = 10_000.0;
/// Повторов пакета потока в имитации не больше.
const MAX_RETRIES: u32 = 100;

/// Параметры имитации.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NetSim {
    /// Время туда и обратно, мс.
    pub rtt_ms: f32,
    /// Разброс задержки в одну сторону, мс: равномерно в ±джиттер.
    pub jitter_ms: f32,
    /// Доля потерь в одну сторону, 0…1.
    pub loss: f32,
}

impl NetSim {
    pub const OFF: NetSim = NetSim { rtt_ms: 0.0, jitter_ms: 0.0, loss: 0.0 };
    pub const WIFI: NetSim = NetSim { rtt_ms: 20.0, jitter_ms: 5.0, loss: 0.0 };
    pub const MOBILE: NetSim = NetSim { rtt_ms: 120.0, jitter_ms: 30.0, loss: 0.01 };
    pub const BAD: NetSim = NetSim { rtt_ms: 250.0, jitter_ms: 60.0, loss: 0.05 };

    /// Профиль по имени или `rtt,джиттер,потери`; `None` — не разобрано.
    pub fn parse(text: &str) -> Option<NetSim> {
        let text = text.trim().to_ascii_lowercase();
        match text.as_str() {
            "" | "0" | "off" => return Some(NetSim::OFF),
            "wifi" => return Some(NetSim::WIFI),
            "mobile" => return Some(NetSim::MOBILE),
            "bad" => return Some(NetSim::BAD),
            _ => {}
        }
        let mut parts = text.split(',').map(|part| part.trim().parse::<f32>().ok());
        let (Some(Some(rtt)), Some(Some(jitter)), Some(Some(loss)), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        // Задержки — до 10 с: огромное число уронило бы сетевой поток в `Duration::from_secs_f32`.
        let valid = |value: f32| value.is_finite() && (0.0..=MAX_DELAY_MS).contains(&value);
        (valid(rtt) && valid(jitter) && loss.is_finite() && (0.0..=100.0).contains(&loss))
            .then_some(NetSim { rtt_ms: rtt, jitter_ms: jitter, loss: loss / 100.0 })
    }

    /// Значение `net_sim` из отладочных переопределений; без него или с ошибкой — выключено.
    pub fn from_debug() -> NetSim {
        let Some(text) = crate::profile::debug_value("net_sim") else {
            return NetSim::OFF;
        };
        match NetSim::parse(&text) {
            Some(sim) => {
                bevy::log::info!(
                    "Сеть: имитация net_sim={text}: RTT {} мс, джиттер {} мс, потери {} %",
                    sim.rtt_ms,
                    sim.jitter_ms,
                    sim.loss * 100.0
                );
                sim
            }
            None => {
                bevy::log::warn!("Сеть: net_sim={text} не разобрано (wifi, mobile, bad или rtt,джиттер,потери)");
                NetSim::OFF
            }
        }
    }

    pub fn is_off(&self) -> bool {
        self.rtt_ms <= 0.0 && self.jitter_ms <= 0.0 && self.loss <= 0.0
    }

    /// Задержка в одну сторону без потерь.
    fn one_way(&self, rng: &mut SimRng) -> Duration {
        let spread = (rng.unit() * 2.0 - 1.0) * self.jitter_ms;
        Duration::from_secs_f32((self.rtt_ms * 0.5 + spread).clamp(0.0, MAX_DELAY_MS) / 1000.0)
    }

    /// Датаграмма: задержка или `None` — потеряна.
    pub fn datagram(&self, rng: &mut SimRng) -> Option<Duration> {
        if self.is_off() {
            return Some(Duration::ZERO);
        }
        (rng.unit() >= self.loss).then(|| self.one_way(rng))
    }

    /// Пакет надёжного потока: каждая потеря добавляет повтор через RTT (не меньше 20 мс, как у
    /// QUIC с наименьшим таймером). При потерях 100 % поток стоит — пакет не доходит (`None`).
    pub fn stream(&self, rng: &mut SimRng) -> Option<Duration> {
        if self.is_off() {
            return Some(Duration::ZERO);
        }
        if self.loss >= 1.0 {
            return None;
        }
        let mut delay = self.one_way(rng);
        let retry = Duration::from_secs_f32(self.rtt_ms.clamp(20.0, MAX_DELAY_MS) / 1000.0);
        for _ in 0..MAX_RETRIES {
            if rng.unit() >= self.loss {
                break;
            }
            delay += retry;
        }
        Some(delay)
    }
}

/// Генератор для имитации (xorshift64*): своя зависимость ради потерь пакетов не нужна.
#[derive(Debug, Clone)]
pub struct SimRng(u64);

impl SimRng {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    /// Засев от часов: у двух копий игры на одном компьютере потери разные.
    pub fn from_clock() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self::new(nanos ^ u64::from(std::process::id()) << 32)
    }

    /// Равномерно в [0, 1).
    pub fn unit(&mut self) -> f32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let value = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (value >> 40) as f32 / (1u64 << 24) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn профили_и_свои_значения() {
        assert_eq!(NetSim::parse("bad"), Some(NetSim::BAD));
        assert_eq!(NetSim::parse(" Mobile "), Some(NetSim::MOBILE));
        assert_eq!(NetSim::parse("wifi"), Some(NetSim::WIFI));
        assert_eq!(NetSim::parse("off"), Some(NetSim::OFF));
        assert_eq!(NetSim::parse("120,30,1"), Some(NetSim { rtt_ms: 120.0, jitter_ms: 30.0, loss: 0.01 }));
        assert_eq!(NetSim::parse("0,0,100").map(|sim| sim.loss), Some(1.0));
        for bad in ["fast", "1,2", "1,2,3,4", "-1,0,0", "10,0,101", "a,b,c", "1e30,0,0", "0,1e30,0"] {
            assert_eq!(NetSim::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn плохая_сеть_задержка_и_потери() {
        let mut rng = SimRng::new(12345);
        let sim = NetSim::BAD;
        let (mut delivered, mut total_ms, mut min_ms, mut max_ms) = (0u32, 0.0f64, f64::MAX, 0.0f64);
        for _ in 0..10_000 {
            if let Some(delay) = sim.datagram(&mut rng) {
                let ms = delay.as_secs_f64() * 1000.0;
                delivered += 1;
                total_ms += ms;
                min_ms = min_ms.min(ms);
                max_ms = max_ms.max(ms);
            }
        }
        let lost = 1.0 - f64::from(delivered) / 10_000.0;
        let mean = total_ms / f64::from(delivered);
        assert!((0.04..=0.06).contains(&lost), "потери {lost}");
        assert!((120.0..=130.0).contains(&mean), "средняя задержка {mean} мс");
        assert!(min_ms >= 64.0 && max_ms <= 186.0, "разброс {min_ms}…{max_ms} мс");
    }

    #[test]
    fn поток_не_теряет_а_ждёт_повтора() {
        let mut rng = SimRng::new(7);
        let sim = NetSim::BAD;
        let delays: Vec<_> = (0..10_000).map(|_| sim.stream(&mut rng).unwrap().as_secs_f64() * 1000.0).collect();
        let retried = delays.iter().filter(|ms| **ms > 186.0).count();
        assert!((400..=600).contains(&retried), "повторов {retried}");
        assert_eq!(NetSim::parse("0,0,100").unwrap().stream(&mut rng), None);
        assert_eq!(NetSim::OFF.datagram(&mut rng), Some(Duration::ZERO));
    }
}
