//! Información y ajustes del proceso (Windows).
//!
//! Hilos, métricas (CPU y memoria) y prioridades.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
};
use windows::core::w;

/// Usa la terminal desde la que se lanzó la app, si la hay.
///
/// El ejecutable publicado es de ventana (sin consola propia), así que sin esto
/// los modos de línea de órdenes no mostrarían nada. Las salidas ya redirigidas
/// a un archivo o una tubería se conservan.
pub fn attach_parent_console() {
    // SAFETY: sólo recibe una constante. Falla sin consecuencias si no hay
    // terminal o si el proceso ya tiene una (compilación de depuración).
    if let Err(e) = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } {
        log::debug!("Sin terminal del proceso padre: {e}");
    }
}

/// Ejecuta `work` en un hilo propio llamado `name`, capturando pánicos para
/// que un fallo al cerrar una sesión no tumbe la app.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    let clean: String = name.chars().filter(|&c| c != '\0').collect();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        // El hook de pánicos ya lo registra en el log; aquí sólo se contiene.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}");
    }
}

/// Segundos de CPU (usuario + núcleo) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: pseudo-handle del propio proceso (no se cierra) y cuatro FILETIME locales.
    let read = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    if read.is_err() {
        return 0.0;
    }
    filetime_secs(kernel) + filetime_secs(user)
}

/// Un FILETIME de duración cuenta intervalos de 100 ns.
fn filetime_secs(time: FILETIME) -> f64 {
    ((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)) as f64 / 1e7
}

/// Clase de calidad de servicio de un hilo (equivale a una prioridad en Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    /// Plazos de cada frame o bloque de audio.
    UserInteractive,
    /// Trabajo que alguien espera (decodificar vídeo, enviar a la red).
    UserInitiated,
    /// Trabajo de fondo sin plazo estricto.
    Utility,
}

/// Fija la prioridad del hilo actual. Devuelve `false` si Windows la rechaza.
///
/// Se queda en la clase normal del proceso (sin tiempo real ni MMCSS): basta
/// para que los plazos de frame y de audio pasen por delante del resto.
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let priority = match qos {
        ThreadQos::UserInteractive => THREAD_PRIORITY_HIGHEST,
        ThreadQos::UserInitiated => THREAD_PRIORITY_ABOVE_NORMAL,
        ThreadQos::Utility => THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: pseudo-handle del hilo actual; sólo cambia su prioridad.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) }.is_ok()
}

/// Pone el hilo actual, hasta que termine, en la clase multimedia de Windows
/// (MMCSS, tarea «Capture»): por delante de los hilos normales de un juego que
/// ocupa toda la CPU. Devuelve `false` si el servicio no está; el hilo conserva
/// entonces su prioridad.
pub fn join_multimedia_class() -> bool {
    let mut task = 0u32;
    // SAFETY: nombre estático terminado en NUL y salida local. El handle no se
    // guarda: Windows deshace el registro al terminar el hilo.
    match unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task) } {
        Ok(_) => true,
        Err(e) => {
            log::warn!("Sin prioridad multimedia para el hilo: {e}");
            false
        }
    }
}

/// Memoria privada del proceso en RAM (la columna «Memoria» del Administrador
/// de tareas), en bytes. Sin ese dato (Windows antiguo), la memoria privada
/// comprometida.
pub fn phys_footprint() -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX2 {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
        ..Default::default()
    };
    // SAFETY: pseudo-handle del propio proceso; `cb` es el tamaño de la estructura
    // que se pasa, que comparte prefijo con PROCESS_MEMORY_COUNTERS.
    let read = |counters: &mut PROCESS_MEMORY_COUNTERS_EX2| unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), (counters as *mut PROCESS_MEMORY_COUNTERS_EX2).cast(), counters.cb)
    };
    if read(&mut counters).is_ok() && counters.PrivateWorkingSetSize > 0 {
        return Some(counters.PrivateWorkingSetSize as u64);
    }
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    read(&mut counters).ok().map(|()| counters.PrivateUsage as u64)
}

/// El hilo principal no tiene run loop que atender en Windows: sólo espera.
pub fn run_main_loop() -> ! {
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_time_grows_with_work() {
        let before = cpu_time_secs();
        let start = std::time::Instant::now();
        let mut x = 0u64;
        while start.elapsed() < std::time::Duration::from_millis(200) {
            x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
        }
        assert!(cpu_time_secs() > before + 0.05, "{before} → {}", cpu_time_secs());
    }

    #[test]
    fn reports_private_memory() {
        let bytes = phys_footprint().unwrap();
        assert!(bytes > 1 << 20, "{bytes}");
    }

    #[test]
    fn thread_priorities_are_accepted() {
        let applied = std::thread::spawn(|| {
            [ThreadQos::UserInteractive, ThreadQos::UserInitiated, ThreadQos::Utility].map(set_thread_qos)
        });
        assert_eq!(applied.join().unwrap(), [true; 3]);
    }

    #[test]
    fn filetime_counts_hundreds_of_nanoseconds() {
        let time = FILETIME { dwLowDateTime: 15_000_000, dwHighDateTime: 0 };
        assert_eq!(filetime_secs(time), 1.5);
    }
}
