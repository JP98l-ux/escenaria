//! Qué parte del audio del sistema se capta: todo o sólo unos programas, y si
//! la música va aparte (ver `engine::music`). Lo fija la configuración y lo
//! sigue el hilo de `engine::system_audio`.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Programa de música que se separa (`None`: ninguno).
    pub music: Option<String>,
    /// Los únicos programas que se captan (`None`: todo lo que suena). Nunca
    /// incluye el de `music`, que va a su propia entrada.
    pub apps: Option<Vec<String>>,
}

#[derive(Default)]
pub struct SystemPlan {
    plan: Mutex<Plan>,
    generation: AtomicU64,
}

impl SystemPlan {
    pub fn set(&self, plan: Plan) {
        let mut current = self.plan.lock();
        if *current != plan {
            *current = plan;
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    /// Versión del plan: sólo cambia con cada `set` distinto.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn current(&self) -> Plan {
        self.plan.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_changes_bump_the_generation() {
        let plan = SystemPlan::default();
        let spotify = Plan { music: Some("Spotify.exe".into()), apps: None };
        plan.set(Plan::default());
        assert_eq!(plan.generation(), 0);
        plan.set(spotify.clone());
        plan.set(spotify.clone());
        assert_eq!(plan.generation(), 1, "el mismo plan no reabre la captura");
        plan.set(Plan { apps: Some(Vec::new()), ..spotify.clone() });
        assert_eq!(plan.generation(), 2, "ningún programa no es lo mismo que todos");
        assert_eq!(plan.current().music, spotify.music);
    }
}
