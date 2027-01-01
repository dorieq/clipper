//! Отладка: при аппаратном сбое печатает, какие библиотеки были в стеке.

use windows::Win32::Foundation::EXCEPTION_INT_DIVIDE_BY_ZERO;
use windows::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};
use windows::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_IMAGE};
use windows::Win32::System::ProcessStatus::GetMappedFileNameW;
use windows::Win32::System::Threading::GetCurrentProcess;

unsafe fn module_of(addr: usize) -> Option<(String, usize)> {
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    if VirtualQuery(Some(addr as *const _), &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) == 0 {
        return None;
    }
    if mbi.State != MEM_COMMIT || mbi.Type != MEM_IMAGE {
        return None;
    }
    let mut buf = [0u16; 520];
    let len = GetMappedFileNameW(GetCurrentProcess(), mbi.AllocationBase, &mut buf) as usize;
    let path = String::from_utf16_lossy(&buf[..len]);
    let name = path.rsplit('\\').next().unwrap_or("?").to_string();
    Some((name, addr - mbi.AllocationBase as usize))
}

unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    let record = &*(*info).ExceptionRecord;
    let code = record.ExceptionCode;
    // Отладочные сообщения библиотек (OutputDebugString) приходят как исключения.
    let raw = code.0 as u32;
    if raw == 0x4001_0006 && record.NumberParameters >= 2 {
        let len = record.ExceptionInformation[0];
        let ptr = record.ExceptionInformation[1] as *const u8;
        let bytes = std::slice::from_raw_parts(ptr, len.saturating_sub(1));
        eprintln!("[отладочный вывод] {}", String::from_utf8_lossy(bytes).trim_end());
        return 0;
    }
    // Исключение C++ (в том числе пойманное внутри чужой библиотеки).
    if raw == 0xE06D_7363 && record.NumberParameters >= 2 {
        let object = record.ExceptionInformation[1];
        let mut what = String::from("?");
        // У потомков std::exception текст лежит сразу после таблицы методов.
        if object != 0 {
            let text = *((object + 8) as *const *const u8);
            let mut mbi = MEMORY_BASIC_INFORMATION::default();
            if !text.is_null()
                && VirtualQuery(Some(text as *const _), &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) != 0
                && mbi.State == MEM_COMMIT
            {
                let mut len = 0;
                while len < 200 && *text.add(len) != 0 {
                    len += 1;
                }
                what = String::from_utf8_lossy(std::slice::from_raw_parts(text, len)).into_owned();
            }
        }
        let ctx = &*(*info).ContextRecord;
        let mut from = Vec::new();
        let mut sp = ctx.Rsp as usize;
        for _ in 0..400 {
            if let Some((name, off)) = module_of(*(sp as *const usize)) {
                if !["KernelBase.dll", "ntdll.dll"].contains(&name.as_str()) && from.len() < 6 {
                    from.push(format!("{name}+0x{off:x}"));
                }
            }
            sp += 8;
        }
        eprintln!("[исключение C++] «{what}», стек: {}", from.join(", "));
        return 0;
    }
    if raw == 0x4001_000A && record.NumberParameters >= 2 {
        let len = record.ExceptionInformation[0];
        let ptr = record.ExceptionInformation[1] as *const u16;
        let chars = std::slice::from_raw_parts(ptr, len.saturating_sub(1));
        eprintln!("[отладочный вывод] {}", String::from_utf16_lossy(chars).trim_end());
        return 0;
    }
    if code != EXCEPTION_INT_DIVIDE_BY_ZERO && code != EXCEPTION_ACCESS_VIOLATION {
        return 0; // EXCEPTION_CONTINUE_SEARCH
    }
    let ctx = &*(*info).ContextRecord;
    eprintln!("СБОЙ 0x{:08X} по адресу {:?}", code.0, module_of(record.ExceptionAddress as usize));
    // Грубый разбор стека: всё, что похоже на адрес внутри библиотеки.
    let mut sp = ctx.Rsp as usize;
    let mut shown = 0;
    let mut last = String::new();
    for _ in 0..6000 {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        if VirtualQuery(Some(sp as *const _), &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) == 0
            || mbi.State != MEM_COMMIT
        {
            break;
        }
        let value = *(sp as *const usize);
        if let Some((name, off)) = module_of(value) {
            if name != last || shown < 12 {
                eprintln!("  {name}+0x{off:x}");
                shown += 1;
            }
            last = name;
        }
        sp += 8;
        if shown > 70 {
            break;
        }
    }
    0
}

pub fn install() {
    unsafe {
        AddVectoredExceptionHandler(1, Some(handler));
    }
}
