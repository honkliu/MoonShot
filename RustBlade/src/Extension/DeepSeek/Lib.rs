use napi::{bindgen_prelude::AsyncTask, Env, Error, Result, Task};
use napi_derive::napi;
use rustblade::memory::MemoryStore;
use std::sync::{Arc, Mutex};

type SharedStore = Arc<Mutex<Option<MemoryStore>>>;

#[napi]
pub struct NativeMemory {
    store: SharedStore,
}

#[napi]
impl NativeMemory {
    #[napi(constructor)]
    pub fn new(directory: String) -> Result<Self> {
        let store =
            MemoryStore::open(directory).map_err(|error| Error::from_reason(error.to_string()))?;
        Ok(Self {
            store: Arc::new(Mutex::new(Some(store))),
        })
    }

    #[napi]
    pub fn request(&self, request: String) -> AsyncTask<MemoryRequest> {
        AsyncTask::new(MemoryRequest {
            store: Arc::clone(&self.store),
            request,
        })
    }

    #[napi]
    pub fn close(&self) -> Result<()> {
        self.store
            .lock()
            .map_err(|_| Error::from_reason("memory store lock is poisoned"))?
            .take();
        Ok(())
    }
}

pub struct MemoryRequest {
    store: SharedStore,
    request: String,
}

impl Task for MemoryRequest {
    type Output = String;
    type JsValue = String;

    fn compute(&mut self) -> Result<Self::Output> {
        let request = serde_json::from_str(&self.request)
            .map_err(|error| Error::from_reason(error.to_string()))?;
        let mut guard = self
            .store
            .lock()
            .map_err(|_| Error::from_reason("memory store lock is poisoned"))?;
        let store = guard
            .as_mut()
            .ok_or_else(|| Error::from_reason("memory store is closed"))?;
        serde_json::to_string(&store.respond(&request))
            .map_err(|error| Error::from_reason(error.to_string()))
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(output)
    }
}
