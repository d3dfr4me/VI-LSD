//! The DXIL validator in `dxil.dll` (`IDxcValidator`), for tests and the
//! offline batch. Translated shaders do not need it: they carry the
//! container hash we compute (`container::hash`).
//!
//! The DLL is found at `VICTORY_DXIL` if set, else the newest Windows SDK's
//! `bin\<version>\x64\dxil.dll`, else wherever `LoadLibrary` finds it.

use std::ffi::c_void;
use std::path::PathBuf;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

type Hresult = i32;

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const CLSID_DXC_VALIDATOR: Guid = Guid(
    0x8ca3_e215,
    0xf728,
    0x4cf3,
    [0x8c, 0xdd, 0x88, 0xaf, 0x91, 0x75, 0x87, 0xa1],
);
const IID_IDXC_VALIDATOR: Guid = Guid(
    0xa6e8_2bd2,
    0x1fd7,
    0x4826,
    [0x98, 0x11, 0x28, 0x57, 0xe7, 0x97, 0xf4, 0x9a],
);
/// `DxcValidatorFlags_InPlaceEdit`: sign the container we pass.
const IN_PLACE_EDIT: u32 = 1;

type CreateInstance =
    unsafe extern "system" fn(*const Guid, *const Guid, *mut *mut c_void) -> Hresult;

/// COM object: a pointer to a table of method pointers.
type Object = *mut *const usize;

unsafe fn method<F: Copy>(obj: Object, slot: usize) -> F {
    // SAFETY: the caller names a slot of the object's interface.
    unsafe { std::mem::transmute_copy(&*(*obj).add(slot)) }
}

unsafe fn release(obj: Object) {
    if !obj.is_null() {
        // SAFETY: slot 2 of every COM interface is Release.
        unsafe { method::<unsafe extern "system" fn(Object) -> u32>(obj, 2)(obj) };
    }
}

/// An `IDxcBlob` over our bytes: QueryInterface, AddRef, Release,
/// GetBufferPointer, GetBufferSize. Lives on the caller's stack.
#[repr(C)]
struct Blob {
    vtable: *const BlobVtable,
    data: *mut u8,
    len: usize,
}

/// IUnknown and IDxcBlob, as raw GUID bytes.
const IUNKNOWN: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
const IDXC_BLOB: [u8; 16] = [
    0x08, 0xfb, 0xa5, 0x8b, 0x95, 0x51, 0xe2, 0x40, 0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02,
];

unsafe extern "system" fn blob_qi(
    this: *mut Blob,
    iid: *const [u8; 16],
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the validator passes valid pointers.
    unsafe {
        if *iid == IUNKNOWN || *iid == IDXC_BLOB {
            *out = this.cast();
            0
        } else {
            *out = std::ptr::null_mut();
            0x8000_4002_u32 as i32 // E_NOINTERFACE
        }
    }
}
unsafe extern "system" fn blob_ref(_: *mut Blob) -> u32 {
    1
}
unsafe extern "system" fn blob_ptr(this: *mut Blob) -> *mut u8 {
    // SAFETY: `this` is our blob.
    unsafe { (*this).data }
}
unsafe extern "system" fn blob_len(this: *mut Blob) -> usize {
    // SAFETY: `this` is our blob.
    unsafe { (*this).len }
}

#[repr(C)]
struct BlobVtable {
    qi: unsafe extern "system" fn(*mut Blob, *const [u8; 16], *mut *mut c_void) -> Hresult,
    add_ref: unsafe extern "system" fn(*mut Blob) -> u32,
    release: unsafe extern "system" fn(*mut Blob) -> u32,
    ptr: unsafe extern "system" fn(*mut Blob) -> *mut u8,
    len: unsafe extern "system" fn(*mut Blob) -> usize,
}

static BLOB_VTABLE: BlobVtable = BlobVtable {
    qi: blob_qi,
    add_ref: blob_ref,
    release: blob_ref,
    ptr: blob_ptr,
    len: blob_len,
};

pub struct Validator {
    object: Object,
}

// SAFETY: the validator object is free-threaded (DXC's validator has no
// thread affinity); calls are serialised by `&mut self`.
unsafe impl Send for Validator {}

impl Validator {
    /// Where `dxil.dll` is looked for.
    pub fn default_path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("VICTORY_DXIL") {
            return Some(p.into());
        }
        let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let mut versions: Vec<PathBuf> = std::fs::read_dir(&kits)
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.path().join(r"x64\dxil.dll"))
            .filter(|p| p.exists())
            .collect();
        versions.sort();
        versions.pop()
    }

    /// Loads `path`'s validator (or `dxil.dll` from the DLL search path).
    pub fn load(path: Option<&std::path::Path>) -> Result<Self, String> {
        let name: Vec<u16> = path
            .map_or_else(|| "dxil.dll".into(), |p| p.as_os_str().to_owned())
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: plain Win32 calls with a NUL-terminated name.
        unsafe {
            let module = LoadLibraryW(name.as_ptr());
            if module.is_null() {
                return Err(format!("cannot load {}", String::from_utf16_lossy(&name)));
            }
            let create = GetProcAddress(module, c"DxcCreateInstance".as_ptr().cast())
                .ok_or("dxil.dll lacks DxcCreateInstance")?;
            let create: CreateInstance = std::mem::transmute(create);
            let mut object = std::ptr::null_mut();
            let hr = create(&CLSID_DXC_VALIDATOR, &IID_IDXC_VALIDATOR, &mut object);
            if hr < 0 || object.is_null() {
                return Err(format!("DxcCreateInstance(validator) failed: {hr:#x}"));
            }
            Ok(Validator {
                object: object.cast(),
            })
        }
    }

    /// Validates `container` and signs it in place; the error text if it
    /// is rejected.
    pub fn validate(&mut self, container: &mut [u8]) -> Result<(), String> {
        let mut blob = Blob {
            vtable: &BLOB_VTABLE,
            data: container.as_mut_ptr(),
            len: container.len(),
        };
        // SAFETY: IDxcValidator::Validate (slot 3) with our blob; then
        // IDxcOperationResult GetStatus (3) and GetErrorBuffer (5), and
        // IDxcBlob GetBufferPointer (3) / GetBufferSize (4).
        unsafe {
            let mut result: Object = std::ptr::null_mut();
            let validate: unsafe extern "system" fn(
                Object,
                *mut Blob,
                u32,
                *mut Object,
            ) -> Hresult = method(self.object, 3);
            let hr = validate(self.object, &mut blob, IN_PLACE_EDIT, &mut result);
            if hr < 0 || result.is_null() {
                return Err(format!("Validate failed: {hr:#x}"));
            }
            let mut status = 0;
            let get_status: unsafe extern "system" fn(Object, *mut Hresult) -> Hresult =
                method(result, 3);
            let got = get_status(result, &mut status);
            if got < 0 {
                release(result);
                return Err(format!("GetStatus failed: {got:#x}"));
            }
            let mut text = String::new();
            if status < 0 {
                let mut errors: Object = std::ptr::null_mut();
                let get_errors: unsafe extern "system" fn(Object, *mut Object) -> Hresult =
                    method(result, 5);
                if get_errors(result, &mut errors) >= 0 && !errors.is_null() {
                    let ptr: unsafe extern "system" fn(Object) -> *const u8 = method(errors, 3);
                    let len: unsafe extern "system" fn(Object) -> usize = method(errors, 4);
                    let (at, n) = (ptr(errors), len(errors));
                    let bytes: &[u8] = if at.is_null() {
                        &[]
                    } else {
                        std::slice::from_raw_parts(at, n)
                    };
                    text = String::from_utf8_lossy(bytes)
                        .trim_end_matches('\0')
                        .trim()
                        .into();
                    release(errors);
                }
                if text.is_empty() {
                    text = format!("rejected ({status:#x})");
                }
            }
            release(result);
            if status < 0 { Err(text) } else { Ok(()) }
        }
    }
}

impl Drop for Validator {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { release(self.object) };
    }
}

/// Victory-LSD (`VICTORY_LSD_DXC_OPT=1`): run Windows SDK `dxcompiler.dll`
/// (`IDxcOptimizer`) LLVM optimization passes over every emitted DXIL module
/// and verify the result with `dxil.dll` (`IDxcValidator`), falling back to the
/// original container if any pass or validation check rejects it.
pub(crate) fn dxc_opt_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_DXC_OPT").is_some_and(|v| v == "1"))
}

const CLSID_DXC_OPTIMIZER: Guid = Guid(
    0xae2c_d79f,
    0xcc22,
    0x453f,
    [0x9b, 0x6b, 0xb1, 0x24, 0xe7, 0xa5, 0x20, 0x4c],
);
const IID_IDXC_OPTIMIZER: Guid = Guid(
    0x2574_0e2e,
    0x9cba,
    0x401b,
    [0x91, 0x19, 0x4f, 0xb4, 0x2f, 0x39, 0xf2, 0x70],
);
const CLSID_DXC_LIBRARY: Guid = Guid(
    0x6245_d6af,
    0x66e0,
    0x48fd,
    [0x80, 0xb4, 0x4d, 0x27, 0x17, 0x96, 0x74, 0x8c],
);
const IID_IDXC_LIBRARY: Guid = Guid(
    0xe520_4dc7,
    0xd18c,
    0x4c3c,
    [0xbd, 0xfb, 0x85, 0x16, 0x73, 0x98, 0x0f, 0xe7],
);

struct DxcOpt {
    opt: Object,
    lib: Object,
    val: Validator,
    tier1_bufs: Vec<Vec<u16>>,
    tier1_ptrs: Vec<*const u16>,
    tier2_bufs: Vec<Vec<u16>>,
    tier2_ptrs: Vec<*const u16>,
}

impl Drop for DxcOpt {
    fn drop(&mut self) {
        unsafe {
            release(self.opt);
            release(self.lib);
        }
    }
}

impl DxcOpt {
    fn load() -> Option<Self> {
        let dxil_path = Validator::default_path()?;
        let val = Validator::load(Some(&dxil_path)).ok()?;
        let dxc_path = dxil_path.with_file_name("dxcompiler.dll");
        let name: Vec<u16> = dxc_path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0])
            .collect();
        unsafe {
            let module = LoadLibraryW(name.as_ptr());
            if module.is_null() {
                return None;
            }
            let create = GetProcAddress(module, c"DxcCreateInstance".as_ptr().cast())?;
            let create: CreateInstance = std::mem::transmute(create);
            let mut opt = std::ptr::null_mut();
            if create(&CLSID_DXC_OPTIMIZER, &IID_IDXC_OPTIMIZER, &mut opt) < 0 || opt.is_null() {
                return None;
            }
            let mut lib = std::ptr::null_mut();
            if create(&CLSID_DXC_LIBRARY, &IID_IDXC_LIBRARY, &mut lib) < 0 || lib.is_null() {
                release(opt.cast());
                return None;
            }
            // Exact 17-pass pipeline from ab-shader-opt-max
            let tier1 = [
                "-early-cse",
                "-simplifycfg",
                "-instcombine",
                "-reassociate",
                "-gvn",
                "-licm",
                "-sccp",
                "-correlated-propagation",
                "-dse",
                "-bdce",
                "-loop-rotate",
                "-indvars",
                "-dxil-loop-deletion",
                "-adce",
                "-dce",
                "-simplifycfg",
                "-hlsl-dxilfinalize",
            ];
            // Tier 2: Safe fallback without CFG/GVN transforms that can violate TGSM/handle phi rules
            let tier2 = [
                "-early-cse",
                "-instcombine",
                "-reassociate",
                "-licm",
                "-sccp",
                "-correlated-propagation",
                "-dse",
                "-bdce",
                "-adce",
                "-dce",
                "-hlsl-dxilfinalize",
            ];
            let tier1_bufs: Vec<Vec<u16>> = tier1
                .iter()
                .map(|s| s.encode_utf16().chain([0]).collect())
                .collect();
            let tier1_ptrs: Vec<*const u16> = tier1_bufs.iter().map(|b| b.as_ptr()).collect();
            let tier2_bufs: Vec<Vec<u16>> = tier2
                .iter()
                .map(|s| s.encode_utf16().chain([0]).collect())
                .collect();
            let tier2_ptrs: Vec<*const u16> = tier2_bufs.iter().map(|b| b.as_ptr()).collect();
            Some(Self {
                opt: opt.cast(),
                lib: lib.cast(),
                val,
                tier1_bufs,
                tier1_ptrs,
                tier2_bufs,
                tier2_ptrs,
            })
        }
    }

    fn run_passes(&self, bc: &[u8], ptrs: &[*const u16]) -> Option<Vec<u8>> {
        let _ = (&self.tier1_bufs, &self.tier2_bufs);
        unsafe {
            // IDxcLibrary::CreateBlobWithEncodingOnHeapCopy (slot 7)
            let create_blob: unsafe extern "system" fn(
                Object,
                *const c_void,
                u32,
                u32,
                *mut Object,
            ) -> Hresult = method(self.lib, 7);
            let mut in_blob: Object = std::ptr::null_mut();
            if create_blob(self.lib, bc.as_ptr().cast(), bc.len() as u32, 0, &mut in_blob) < 0
                || in_blob.is_null()
            {
                return None;
            }
            // IDxcOptimizer::RunOptimizer (slot 5)
            let run_opt: unsafe extern "system" fn(
                Object,
                Object,
                *const *const u16,
                u32,
                *mut Object,
                *mut Object,
            ) -> Hresult = method(self.opt, 5);
            let mut out_mod: Object = std::ptr::null_mut();
            let mut out_txt: Object = std::ptr::null_mut();
            let hr = run_opt(
                self.opt,
                in_blob,
                ptrs.as_ptr(),
                ptrs.len() as u32,
                &mut out_mod,
                &mut out_txt,
            );
            release(in_blob);
            release(out_txt);
            if hr < 0 || out_mod.is_null() {
                release(out_mod);
                return None;
            }
            let ptr: unsafe extern "system" fn(Object) -> *const u8 = method(out_mod, 3);
            let len: unsafe extern "system" fn(Object) -> usize = method(out_mod, 4);
            let (at, n) = (ptr(out_mod), len(out_mod));
            let res = if at.is_null() || n < 4 {
                None
            } else {
                Some(std::slice::from_raw_parts(at, n).to_vec())
            };
            release(out_mod);
            res
        }
    }
}

fn replace_dxil_in_container(container: &[u8], new_bc: &[u8]) -> Option<Vec<u8>> {
    if container.len() < 32 || &container[0..4] != b"DXBC" {
        return None;
    }
    let nparts = u32::from_le_bytes(container[28..32].try_into().ok()?) as usize;
    if container.len() < 32 + nparts * 4 {
        return None;
    }
    let mut parts: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(nparts);
    let mut replaced = false;
    for i in 0..nparts {
        let off = u32::from_le_bytes(container[32 + i * 4..36 + i * 4].try_into().ok()?) as usize;
        if off + 8 > container.len() {
            return None;
        }
        let fourcc: [u8; 4] = container[off..off + 4].try_into().ok()?;
        let plen = u32::from_le_bytes(container[off + 4..off + 8].try_into().ok()?) as usize;
        if off + 8 + plen > container.len() {
            return None;
        }
        let body = &container[off + 8..off + 8 + plen];
        if &fourcc == b"DXIL" && body.len() >= 24 {
            let pad = (4 - (new_bc.len() & 3)) & 3;
            let mut new_body = Vec::with_capacity(24 + new_bc.len() + pad);
            new_body.extend_from_slice(&body[..24]);
            let total_dwords = ((24 + new_bc.len() + pad) / 4) as u32;
            new_body[4..8].copy_from_slice(&total_dwords.to_le_bytes());
            new_body[20..24].copy_from_slice(&(new_bc.len() as u32).to_le_bytes());
            new_body.extend_from_slice(new_bc);
            new_body.resize(24 + new_bc.len() + pad, 0);
            parts.push((fourcc, new_body));
            replaced = true;
        } else {
            parts.push((fourcc, body.to_vec()));
        }
    }
    if !replaced {
        return None;
    }
    let part_refs: Vec<(&[u8; 4], &[u8])> = parts.iter().map(|(f, b)| (f, b.as_slice())).collect();
    Some(super::container::build(&part_refs))
}

/// Runs `IDxcOptimizer` on `bitcode` inside `container`, rebuilds the DXBC
/// container, and validates/signs it via `dxil.dll`. Tries full Tier-1 passes
/// first, then falls back to safe Tier-2 passes if validation fails.
pub(crate) fn optimise_container(container: &[u8], bitcode: &[u8]) -> Option<Vec<u8>> {
    thread_local! {
        static STATE: std::cell::RefCell<Option<Option<DxcOpt>>> = const { std::cell::RefCell::new(None) };
    }
    STATE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let opt = slot.get_or_insert_with(DxcOpt::load).as_mut()?;
        if let Some(new_bc) = opt.run_passes(bitcode, &opt.tier1_ptrs)
            && let Some(mut rebuilt) = replace_dxil_in_container(container, &new_bc)
            && opt.val.validate(&mut rebuilt).is_ok()
        {
            return Some(rebuilt);
        }
        if let Some(new_bc) = opt.run_passes(bitcode, &opt.tier2_ptrs)
            && let Some(mut rebuilt) = replace_dxil_in_container(container, &new_bc)
            && opt.val.validate(&mut rebuilt).is_ok()
        {
            return Some(rebuilt);
        }
        None
    })
}
