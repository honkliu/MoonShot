use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use rustblade::memory::MemoryStore;
use std::path::PathBuf;
use std::sync::Mutex;

#[pyclass(module = "moonshot_memory._native", frozen)]
struct NativeMemory {
    store: Mutex<Option<MemoryStore>>,
}

#[pymethods]
impl NativeMemory {
    #[new]
    fn new(py: Python<'_>, directory: PathBuf) -> PyResult<Self> {
        py.detach(|| {
            let store = MemoryStore::open(directory)
                .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
            Ok(Self {
                store: Mutex::new(Some(store)),
            })
        })
    }

    fn request(&self, py: Python<'_>, request: &str) -> PyResult<String> {
        let request = serde_json::from_str(request)
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        py.detach(|| {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| PyRuntimeError::new_err("memory store lock is poisoned"))?;
            let store = guard
                .as_mut()
                .ok_or_else(|| PyRuntimeError::new_err("memory store is closed"))?;
            serde_json::to_string(&store.respond(&request))
                .map_err(|error| PyRuntimeError::new_err(error.to_string()))
        })
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            self.store
                .lock()
                .map_err(|_| PyRuntimeError::new_err("memory store lock is poisoned"))?
                .take();
            Ok(())
        })
    }
}

#[pymodule]
fn _native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeMemory>()
}
