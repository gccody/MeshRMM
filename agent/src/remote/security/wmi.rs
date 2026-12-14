//! A small WMI client: connects to a namespace, runs WQL queries, reads
//! properties and calls methods. Use it on a thread [`Com`] initialized.
use anyhow::Context;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoSetProxyBlanket, CoUninitialize, EOAC_NONE, RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
    RPC_C_IMP_LEVEL_IMPERSONATE, SAFEARRAY,
};
use windows::Win32::System::Ole::{SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Variant::{VARIANT, VT_ARRAY, VT_BSTR};
use windows::Win32::System::Wmi::{
    IEnumWbemClassObject, IWbemClassObject, IWbemLocator, IWbemServices, WBEM_E_INVALID_CLASS,
    WBEM_E_INVALID_NAMESPACE, WBEM_E_NOT_FOUND, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_FLAG_RETURN_WBEM_COMPLETE, WBEM_INFINITE, WbemLocator,
};
use windows::core::{BSTR, HSTRING, PCWSTR};

/// COM, initialized on this thread until dropped.
pub(super) struct Com {
    initialized: bool,
}

impl Com {
    pub(super) fn new() -> Self {
        // SAFETY: called on the thread that uses COM, and undone on drop.
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { initialized }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: balances the successful CoInitializeEx in `new`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Whether `error` says a namespace, class or object doesn't exist, which
/// is how WMI says a feature isn't installed.
fn absent(error: &windows::core::Error) -> bool {
    [
        WBEM_E_INVALID_NAMESPACE,
        WBEM_E_INVALID_CLASS,
        WBEM_E_NOT_FOUND,
    ]
    .iter()
    .any(|status| error.code().0 == status.0)
}

pub(super) struct Namespace {
    services: IWbemServices,
    name: &'static str,
}

impl Namespace {
    /// Connects to the local namespace `name`, such as `root\CIMV2`, or
    /// `None` if this computer doesn't have it.
    pub(super) fn connect(name: &'static str) -> anyhow::Result<Option<Self>> {
        // SAFETY: COM is initialized on this thread (see `Com`).
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }
                .context("could not start WMI")?;
        let empty = BSTR::new();
        // SAFETY: every argument is a valid BSTR or null.
        let services = match unsafe {
            locator.ConnectServer(&BSTR::from(name), &empty, &empty, &empty, 0, &empty, None)
        } {
            Ok(services) => services,
            Err(error) if absent(&error) => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("could not connect to WMI {name}"));
            }
        };
        // SAFETY: `services` is a live proxy; the blanket asks for an
        // encrypted, impersonating connection as WMI's own clients do.
        unsafe {
            CoSetProxyBlanket(
                &services,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
        }
        .with_context(|| format!("could not secure the WMI {name} connection"))?;
        Ok(Some(Self { services, name }))
    }

    /// The objects a WQL query finds, or `None` if its class doesn't exist
    /// here.
    pub(super) fn query(&self, wql: &str) -> anyhow::Result<Option<Vec<Object>>> {
        // SAFETY: the BSTRs outlive the call.
        let objects = match unsafe {
            self.services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(wql),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        } {
            Ok(objects) => objects,
            Err(error) if absent(&error) => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("WMI {} could not run {wql}", self.name));
            }
        };
        match collect(&objects) {
            Ok(objects) => Ok(Some(objects)),
            Err(error) if absent(&error) => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("WMI {} could not run {wql}", self.name))
            }
        }
    }

    /// Calls the method `method` of the object at `path` (its `__PATH`),
    /// with the inputs `inputs`, and returns its outputs.
    pub(super) fn call(
        &self,
        class: &str,
        path: &str,
        method: &str,
        inputs: &[(&str, VARIANT)],
    ) -> anyhow::Result<Object> {
        let context = || format!("WMI {class}.{method} failed");
        let mut definition = None;
        // SAFETY: `definition` is writable; no call result is asked for.
        unsafe {
            self.services.GetObject(
                &BSTR::from(class),
                WBEM_FLAG_RETURN_WBEM_COMPLETE,
                None,
                Some(&mut definition),
                None,
            )
        }
        .with_context(context)?;
        let definition = definition.with_context(context)?;
        let method_name = HSTRING::from(method);
        let mut signature = None;
        // SAFETY: the name is NUL-terminated; no output signature is asked
        // for.
        unsafe {
            definition.GetMethod(
                PCWSTR(method_name.as_ptr()),
                0,
                &mut signature,
                std::ptr::null_mut(),
            )
        }
        .with_context(context)?;
        let parameters = match signature {
            Some(signature) => {
                // SAFETY: `signature` is a live class object.
                let parameters = unsafe { signature.SpawnInstance(0) }.with_context(context)?;
                for (name, value) in inputs {
                    let name = HSTRING::from(*name);
                    // SAFETY: the name is NUL-terminated and `value` lives
                    // through the call; 0 keeps the property's own type.
                    unsafe { parameters.Put(PCWSTR(name.as_ptr()), 0, value, 0) }
                        .with_context(context)?;
                }
                Some(parameters)
            }
            None => None,
        };
        let mut outputs = None;
        // SAFETY: the BSTRs outlive the call and `outputs` is writable.
        unsafe {
            self.services.ExecMethod(
                &BSTR::from(path),
                &BSTR::from(method),
                Default::default(),
                None,
                parameters.as_ref(),
                Some(&mut outputs),
                None,
            )
        }
        .with_context(context)?;
        outputs.map(Object).with_context(context)
    }
}

fn collect(objects: &IEnumWbemClassObject) -> windows::core::Result<Vec<Object>> {
    let mut found = Vec::new();
    loop {
        let mut batch = [None];
        let mut returned = 0u32;
        // SAFETY: `batch` and `returned` are writable.
        let result = unsafe { objects.Next(WBEM_INFINITE, &mut batch, &mut returned) };
        result.ok()?;
        if returned == 0 {
            return Ok(found);
        }
        found.extend(batch.into_iter().flatten().map(Object));
    }
}

/// A WMI object: a class's instance or a method's outputs.
pub(super) struct Object(IWbemClassObject);

impl Object {
    /// The property `name`, empty (`VT_EMPTY` or `VT_NULL`) when unset.
    fn get(&self, name: &str) -> Option<VARIANT> {
        let name = HSTRING::from(name);
        let mut value = VARIANT::default();
        // SAFETY: the name is NUL-terminated and `value` is writable.
        unsafe { self.0.Get(PCWSTR(name.as_ptr()), 0, &mut value, None, None) }.ok()?;
        Some(value)
    }

    pub(super) fn string(&self, name: &str) -> Option<String> {
        let value = self.get(name)?;
        if value.vt() != VT_BSTR {
            return None;
        }
        BSTR::try_from(&value).ok().map(|text| text.to_string())
    }

    pub(super) fn u32(&self, name: &str) -> Option<u32> {
        let value = self.get(name)?;
        if value.is_empty() {
            return None;
        }
        u32::try_from(&value).ok()
    }

    pub(super) fn bool(&self, name: &str) -> Option<bool> {
        let value = self.get(name)?;
        if value.is_empty() {
            return None;
        }
        bool::try_from(&value).ok()
    }

    /// A property that is an array of strings.
    pub(super) fn strings(&self, name: &str) -> Vec<String> {
        let Some(value) = self.get(name) else {
            return Vec::new();
        };
        if value.vt() != VT_ARRAY | VT_BSTR {
            return Vec::new();
        }
        // SAFETY: the type says the union holds a SAFEARRAY of BSTRs, which
        // `value` owns until it is dropped after this.
        let array: *const SAFEARRAY = unsafe { value.Anonymous.Anonymous.Anonymous.parray };
        if array.is_null() {
            return Vec::new();
        }
        // SAFETY: `array` is a live one-dimensional array.
        let (Ok(lower), Ok(upper)) = (unsafe { SafeArrayGetLBound(array, 1) }, unsafe {
            SafeArrayGetUBound(array, 1)
        }) else {
            return Vec::new();
        };
        let mut strings = Vec::new();
        for index in lower..=upper {
            let mut element = BSTR::new();
            // SAFETY: `index` is within the bounds; the element is copied
            // into `element`, which frees it.
            if unsafe { SafeArrayGetElement(array, &index, (&raw mut element).cast()) }.is_ok() {
                strings.push(element.to_string());
            }
        }
        strings
    }
}
