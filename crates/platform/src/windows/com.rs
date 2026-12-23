//! Inicialización de COM: por hilo (`Com`) o del MTA del proceso (`Mta`).

use windows::Win32::System::Com::{
    CO_MTA_USAGE_COOKIE, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoDecrementMTAUsage, CoIncrementMTAUsage, CoInitializeEx, CoUninitialize,
};

/// COM inicializado en este hilo mientras viva. Si el hilo ya lo tenía en
/// otro modo (la UI usa STA), se usa tal cual y no se desinicializa.
pub(crate) struct Com {
    owned: bool,
}

impl Com {
    pub(crate) fn init() -> Self {
        // SAFETY: sin reservado; se empareja con `CoUninitialize` en `Drop` sólo si tuvo éxito.
        let owned = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { owned }
    }

    /// Apartamento de un solo hilo, el que exigen las ventanas y WebView2.
    pub(crate) fn init_sta() -> Self {
        // SAFETY: como en `init`.
        let owned = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        Self { owned }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: empareja el `CoInitializeEx` correcto de este mismo hilo.
            unsafe { CoUninitialize() };
        }
    }
}

/// Mantiene vivo el apartamento MTA del proceso mientras viva: así los hilos
/// que no inicializan COM (audio, vídeo) pueden usar objetos COM sin afinidad.
pub(crate) struct Mta(CO_MTA_USAGE_COOKIE);

impl Mta {
    pub(crate) fn acquire() -> windows::core::Result<Self> {
        // SAFETY: sin punteros; se empareja con `CoDecrementMTAUsage` en `Drop`.
        unsafe { CoIncrementMTAUsage() }.map(Self)
    }
}

impl Drop for Mta {
    fn drop(&mut self) {
        // SAFETY: cookie propia de `acquire`, liberada una vez.
        let _ = unsafe { CoDecrementMTAUsage(self.0) };
    }
}
