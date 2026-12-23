//! Datos y estado del equipo: sistema, energía, idioma, disco y reposo.
//! Tipos comunes aquí; la implementación, en `windows/host.rs`.

#[path = "windows/host.rs"]
mod imp;

pub use imp::*;

/// Estado térmico del sistema.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Thermal {
    #[default]
    Nominal,
    Fair,
    Serious,
    Critical,
}

/// Datos del equipo que Twitch usa para decidir las calidades.
pub struct HostInfo {
    pub cpu: String,
    pub physical_cores: u64,
    pub logical_cores: u64,
    pub total_memory: u64,
    pub free_memory: u64,
    pub os_name: &'static str,
    pub os_version: String,
    pub os_release: String,
    pub gpu_model: String,
    pub gpu_vendor_id: u32,
}
