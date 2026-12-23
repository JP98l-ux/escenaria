//! Uso de la GPU con los contadores de rendimiento «GPU Engine» (PDH), los
//! mismos que lee el Administrador de tareas.
//!
//! Cada instancia del contador es un par proceso × motor de la GPU
//! (`pid_1234_luid_0x0_0xC3F2_phys_0_eng_0_engtype_3D`). El uso de un motor
//! es la suma de sus procesos, y el de la GPU, el del motor más ocupado.
//!
//! Un contador de porcentaje necesita dos muestras: la consulta vive entre
//! llamadas en un estático (la API es una función libre)
//! y la primera llamada devuelve `None`.

use std::collections::HashMap;
use std::sync::Mutex;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER,
    PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::w;

/// Ruta del contador en inglés (válida en cualquier idioma del sistema).
const ENGINE_COUNTER: windows::core::PCWSTR = w!(r"\GPU Engine(*)\Utilization Percentage");

/// Consulta abierta y si ya tiene una muestra con la que comparar.
struct Query {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    primed: bool,
}

// SAFETY: los handles de PDH no están atados al hilo que los creó; el `Mutex`
// garantiza que sólo un hilo los usa a la vez.
unsafe impl Send for Query {}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: `query` es una consulta abierta por `open` que nadie más cierra.
        unsafe { PdhCloseQuery(self.query) };
    }
}

static QUERY: Mutex<Option<Query>> = Mutex::new(None);

/// Uso (0–100) del motor de GPU más ocupado de todos los adaptadores, o
/// `None` en la primera llamada o si los contadores no están disponibles.
pub(crate) fn gpu_utilization() -> Option<f32> {
    let mut slot = QUERY.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        *slot = open();
    }
    let query = slot.as_mut()?;
    // SAFETY: `query.query` es una consulta abierta.
    if unsafe { PdhCollectQueryData(query.query) } != ERROR_SUCCESS.0 {
        *slot = None;
        return None;
    }
    if !std::mem::replace(&mut query.primed, true) {
        return None;
    }
    busiest_engine(&read_instances(query.counter)?)
}

fn open() -> Option<Query> {
    let mut query = PDH_HQUERY::default();
    // SAFETY: `query` es una salida local; sin fuente de datos = contadores en vivo.
    if unsafe { PdhOpenQueryW(None, 0, &mut query) } != ERROR_SUCCESS.0 {
        return None;
    }
    let mut counter = PDH_HCOUNTER::default();
    // SAFETY: `query` acaba de abrirse y `counter` es una salida local.
    if unsafe { PdhAddEnglishCounterW(query, ENGINE_COUNTER, 0, &mut counter) } != ERROR_SUCCESS.0 {
        // SAFETY: la consulta está abierta y no se usa después.
        unsafe { PdhCloseQuery(query) };
        return None;
    }
    Some(Query { query, counter, primed: false })
}

/// Nombre y valor de cada instancia con un dato válido.
fn read_instances(counter: PDH_HCOUNTER) -> Option<Vec<(String, f64)>> {
    let (mut bytes, mut count) = (0u32, 0u32);
    // SAFETY: sin búfer, la llamada sólo escribe el tamaño necesario.
    let status = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, None) };
    if status != PDH_MORE_DATA || bytes == 0 {
        return None;
    }
    // Elementos seguidos de sus nombres; `u64` alinea los `f64` del elemento.
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(size_of::<u64>())];
    let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    // SAFETY: `buffer` mide al menos `bytes` bytes, alineado para los elementos.
    let status = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, Some(items)) };
    if status != ERROR_SUCCESS.0 {
        return None;
    }
    // SAFETY: PDH ha escrito `count` elementos al principio de `buffer`, que
    // sigue vivo mientras se leen.
    let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
    let valid = |status| status == PDH_CSTATUS_VALID_DATA || status == PDH_CSTATUS_NEW_DATA;
    Some(
        items
            .iter()
            .filter(|item| valid(item.FmtValue.CStatus) && !item.szName.is_null())
            .map(|item| {
                // SAFETY: `szName` apunta a una cadena terminada en cero dentro de `buffer`.
                let name = unsafe { item.szName.to_string() }.unwrap_or_default();
                // SAFETY: con `PDH_FMT_DOUBLE` el valor es `doubleValue`.
                (name, unsafe { item.FmtValue.Anonymous.doubleValue })
            })
            .collect(),
    )
}

/// Suma el uso de cada motor (`luid…_eng_N`) entre procesos y devuelve el
/// mayor, limitado a 0–100. `None` si ninguna instancia tiene ese formato.
fn busiest_engine(instances: &[(String, f64)]) -> Option<f32> {
    let mut engines: HashMap<&str, f64> = HashMap::new();
    for (name, value) in instances {
        let Some(engine) = engine_key(name) else { continue };
        *engines.entry(engine).or_default() += value.max(0.0);
    }
    engines.into_values().reduce(f64::max).map(|busiest| busiest.min(100.0) as f32)
}

/// El tramo `luid_…_eng_N` del nombre de una instancia, que identifica el motor.
fn engine_key(name: &str) -> Option<&str> {
    let start = name.find("luid_")?;
    let end = name[start..].find("_engtype_").map_or(name.len(), |at| start + at);
    Some(&name[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(pid: u32, engine: u32, kind: &str, value: f64) -> (String, f64) {
        (format!("pid_{pid}_luid_0x00000000_0x0000C3F2_phys_0_eng_{engine}_engtype_{kind}"), value)
    }

    #[test]
    fn sums_processes_per_engine_and_takes_the_busiest() {
        let instances = [
            instance(10, 0, "3D", 30.0),
            instance(20, 0, "3D", 25.0),
            instance(10, 4, "VideoEncode", 40.0),
            ("_Total".into(), 99.0),
        ];
        assert_eq!(busiest_engine(&instances), Some(55.0));
    }

    #[test]
    fn caps_at_100_and_ignores_negative_values() {
        assert_eq!(busiest_engine(&[instance(1, 0, "3D", 80.0), instance(2, 0, "3D", 70.0)]), Some(100.0));
        assert_eq!(busiest_engine(&[instance(1, 0, "3D", -5.0)]), Some(0.0));
        assert_eq!(busiest_engine(&[]), None);
    }

    #[test]
    fn separates_engines_of_different_adapters() {
        let other = ("pid_1_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D".to_string(), 20.0);
        assert_eq!(busiest_engine(&[instance(1, 0, "3D", 15.0), other]), Some(20.0));
    }

    #[test]
    fn reads_live_counters_on_the_second_call() {
        // La primera muestra no da porcentaje; la segunda, sí (si el sistema
        // publica los contadores, como cualquier Windows 10+ con GPU WDDM 2).
        let _ = gpu_utilization();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let usage = gpu_utilization().expect("uso de GPU");
        assert!((0.0..=100.0).contains(&usage), "{usage}");
    }
}
