//! Отладка: обращается к библиотеке AMD AMF (amfrt64.dll) напрямую, минуя
//! Media Foundation, и включает её журнал в консоль. Интерфейсы AMF — это
//! таблицы методов C++; номера методов взяты из открытых заголовков AMF SDK.

use std::ffi::c_void;

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::capture::Gpu;

type Obj = *mut *const usize;

unsafe fn method(obj: Obj, index: usize) -> usize {
    *(*obj).add(index)
}

pub fn run(gpu: &Gpu, component: &str) {
    unsafe {
        let lib = match LoadLibraryW(w!("amfrt64.dll")) {
            Ok(l) => l,
            Err(e) => return println!("amfrt64.dll не загружается: {e}"),
        };
        let Some(init) = GetProcAddress(lib, windows::core::s!("AMFInit")) else {
            return println!("в amfrt64.dll нет AMFInit");
        };
        let query: Option<unsafe extern "C" fn(*mut u64) -> i32> =
            GetProcAddress(lib, windows::core::s!("AMFQueryVersion")).map(|f| std::mem::transmute(f));
        let mut version = 0u64;
        if let Some(q) = query {
            q(&mut version);
        }
        println!(
            "AMF runtime: версия {}.{}.{}.{}",
            version >> 48,
            (version >> 32) & 0xffff,
            (version >> 16) & 0xffff,
            version & 0xffff
        );

        let init: unsafe extern "C" fn(u64, *mut Obj) -> i32 = std::mem::transmute(init);
        let mut factory: Obj = std::ptr::null_mut();
        let r = init(version, &mut factory);
        println!("AMFInit -> {r}");
        if r != 0 || factory.is_null() {
            return;
        }

        // AMFFactory: 0 CreateContext, 1 CreateComponent, 5 GetTrace.
        let get_trace: unsafe extern "C" fn(Obj, *mut Obj) -> i32 = std::mem::transmute(method(factory, 5));
        let mut trace: Obj = std::ptr::null_mut();
        get_trace(factory, &mut trace);
        if !trace.is_null() {
            // AMFTrace: 2 SetGlobalLevel, 4 EnableWriter, 10 SetWriterLevel.
            let set_level: unsafe extern "C" fn(Obj, i32) -> i32 = std::mem::transmute(method(trace, 2));
            let enable: unsafe extern "C" fn(Obj, PCWSTR, bool) -> bool = std::mem::transmute(method(trace, 4));
            let writer_level: unsafe extern "C" fn(Obj, PCWSTR, i32) -> i32 = std::mem::transmute(method(trace, 10));
            set_level(trace, 4);
            enable(trace, w!("Console"), true);
            writer_level(trace, w!("Console"), 4);
        }

        let create_context: unsafe extern "C" fn(Obj, *mut Obj) -> i32 = std::mem::transmute(method(factory, 0));
        let mut context: Obj = std::ptr::null_mut();
        let r = create_context(factory, &mut context);
        println!("CreateContext -> {r}");
        if r != 0 || context.is_null() {
            return;
        }

        // AMFContext: 13 методов базовых интерфейсов, затем 13 Terminate,
        // 14 InitDX9, 15 GetDX9Device, 16 LockDX9, 17 UnlockDX9, 18 InitDX11.
        let init_dx11: unsafe extern "C" fn(Obj, *mut c_void, i32) -> i32 = std::mem::transmute(method(context, 18));
        let r = init_dx11(context, gpu.device.as_raw(), 110);
        println!("InitDX11 (устройство «{}») -> {r}", gpu.adapter_name);

        let id: Vec<u16> = component.encode_utf16().chain([0]).collect();
        let create_component: unsafe extern "C" fn(Obj, Obj, PCWSTR, *mut Obj) -> i32 =
            std::mem::transmute(method(factory, 1));
        let mut comp: Obj = std::ptr::null_mut();
        let r = create_component(factory, context, PCWSTR(id.as_ptr()), &mut comp);
        println!("CreateComponent({component}) -> {r}");
    }
}
