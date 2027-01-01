//! Замер памяти и процессорного времени самого процесса записи.

use std::collections::HashMap;

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Memory::{
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_IMAGE, MEM_MAPPED,
};
use windows::Win32::System::ProcessStatus::{
    EmptyWorkingSet, GetMappedFileNameW, GetProcessMemoryInfo, QueryWorkingSetEx,
    PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX, PSAPI_WORKING_SET_EX_INFORMATION,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

fn ticks(t: FILETIME) -> u64 {
    ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
}

/// Рабочий набор и собственная память процесса в мегабайтах.
pub fn memory_mb() -> (f64, f64) {
    unsafe {
        let mut mem = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut mem as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            size,
        );
        (mem.WorkingSetSize as f64 / 1_048_576.0, mem.PrivateUsage as f64 / 1_048_576.0)
    }
}

/// Печатает память на очередном шаге запуска, чтобы видеть, что сколько стоит.
pub fn stage(name: &str) {
    let (working, private) = memory_mb();
    println!("  память после шага «{name}»: {working:.1} МБ (собственная {private:.1} МБ)");
}

pub fn print(elapsed_secs: f64) {
    const MB: f64 = 1_048_576.0;
    unsafe {
        let process = GetCurrentProcess();

        let mut mem = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(process, &mut mem as *mut _ as *mut PROCESS_MEMORY_COUNTERS, size)
            .is_ok()
        {
            println!(
                "память: сейчас {:.1} МБ, пик {:.1} МБ, собственная {:.1} МБ",
                mem.WorkingSetSize as f64 / MB,
                mem.PeakWorkingSetSize as f64 / MB,
                mem.PrivateUsage as f64 / MB
            );
        }

        let (mut created, mut exited, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        if GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).is_ok() {
            let cpu = (ticks(kernel) + ticks(user)) as f64 / 10_000_000.0;
            println!(
                "процессор: {cpu:.2} с за {elapsed_secs:.1} с записи ({:.1}% одного ядра)",
                cpu / elapsed_secs * 100.0
            );
        }
    }
}

/// Выгружает из оперативной памяти все страницы процесса. Те, что реально
/// нужны для работы, вернутся при следующем обращении; остальные — нет.
pub fn trim() {
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

#[derive(Default, Clone)]
struct Usage {
    committed: usize,
    resident: usize,
    resident_private: usize,
}

impl Usage {
    fn add(&mut self, other: &Usage) {
        self.committed += other.committed;
        self.resident += other.resident;
        self.resident_private += other.resident_private;
    }
}

/// Разбор адресного пространства: что занимает оперативную память.
///
/// «В памяти» — страницы, которые сейчас лежат в ОЗУ. «Только наши» — из них те,
/// что не делятся с другими процессами (это число показывает Диспетчер задач).
pub fn dump(title: &str) {
    const PAGE: usize = 4096;
    const MB: f64 = 1_048_576.0;
    let mut by_kind: [Usage; 3] = Default::default(); // образы, отображённые файлы, собственная
    let mut images: HashMap<String, Usage> = HashMap::new();
    let mut private_blocks: HashMap<usize, Usage> = HashMap::new();

    unsafe {
        let process = GetCurrentProcess();
        let mut addr = 0usize;
        let mut info: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = Vec::new();
        loop {
            let mut mbi = MEMORY_BASIC_INFORMATION::default();
            let got = VirtualQuery(
                Some(addr as *const _),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            );
            if got == 0 {
                break;
            }
            let base = mbi.BaseAddress as usize;
            let next = base + mbi.RegionSize;
            if mbi.State == MEM_COMMIT {
                let mut usage = Usage { committed: mbi.RegionSize, ..Default::default() };
                let mut page = base;
                while page < next {
                    let count = ((next - page) / PAGE).min(16384);
                    info.clear();
                    info.extend((0..count).map(|i| PSAPI_WORKING_SET_EX_INFORMATION {
                        VirtualAddress: (page + i * PAGE) as *mut _,
                        ..Default::default()
                    }));
                    let bytes = (count * std::mem::size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32;
                    if QueryWorkingSetEx(process, info.as_mut_ptr() as *mut _, bytes).is_ok() {
                        for entry in &info {
                            let flags = entry.VirtualAttributes.Flags;
                            if flags & 1 != 0 {
                                usage.resident += PAGE;
                                if (flags >> 15) & 1 == 0 {
                                    usage.resident_private += PAGE;
                                }
                            }
                        }
                    }
                    page += count * PAGE;
                }

                let kind = if mbi.Type == MEM_IMAGE {
                    0
                } else if mbi.Type == MEM_MAPPED {
                    1
                } else {
                    2
                };
                by_kind[kind].add(&usage);
                if kind == 2 {
                    private_blocks.entry(mbi.AllocationBase as usize).or_default().add(&usage);
                } else {
                    let mut buf = [0u16; 520];
                    let len = GetMappedFileNameW(process, mbi.AllocationBase, &mut buf) as usize;
                    let path = String::from_utf16_lossy(&buf[..len]);
                    let name = path.rsplit('\\').next().unwrap_or("").to_string();
                    let name = if name.is_empty() { "(без имени)".to_string() } else { name };
                    images.entry(name).or_default().add(&usage);
                }
            }
            if next <= addr {
                break;
            }
            addr = next;
        }
    }

    let mb = |v: usize| v as f64 / MB;
    println!("--- разбор памяти: {title} ---");
    println!("{:<34}{:>12}{:>12}{:>14}", "", "выделено", "в памяти", "только наши");
    for (name, u) in ["библиотеки (dll, exe)", "отображённые файлы", "собственная память"]
        .iter()
        .zip(by_kind.iter())
    {
        println!(
            "{:<34}{:>10.1} МБ{:>9.1} МБ{:>11.1} МБ",
            name,
            mb(u.committed),
            mb(u.resident),
            mb(u.resident_private)
        );
    }
    let total = by_kind.iter().fold(Usage::default(), |mut a, u| {
        a.add(u);
        a
    });
    println!(
        "{:<34}{:>10.1} МБ{:>9.1} МБ{:>11.1} МБ",
        "всего",
        mb(total.committed),
        mb(total.resident),
        mb(total.resident_private)
    );

    let mut files: Vec<_> = images.into_iter().collect();
    files.sort_by_key(|(_, u)| std::cmp::Reverse(u.resident));
    println!("крупнейшие библиотеки и файлы (в памяти / только наши):");
    for (name, u) in files.iter().take(14) {
        println!("  {:<40}{:>7.1} / {:>5.1} МБ", name, mb(u.resident), mb(u.resident_private));
    }
    let rest = files.iter().skip(14).fold(Usage::default(), |mut a, (_, u)| {
        a.add(u);
        a
    });
    println!(
        "  {:<40}{:>7.1} / {:>5.1} МБ",
        format!("остальные ({} шт.)", files.len().saturating_sub(14)),
        mb(rest.resident),
        mb(rest.resident_private)
    );

    let mut blocks: Vec<_> = private_blocks.into_values().collect();
    blocks.sort_by_key(|u| std::cmp::Reverse(u.resident));
    println!("крупнейшие блоки собственной памяти (выделено / в памяти):");
    for u in blocks.iter().take(8) {
        println!("  {:>7.1} / {:>5.1} МБ", mb(u.committed), mb(u.resident));
    }
    let rest = blocks.iter().skip(8).fold(Usage::default(), |mut a, u| {
        a.add(u);
        a
    });
    println!(
        "  {:>7.1} / {:>5.1} МБ — остальные блоки ({} шт.)",
        mb(rest.committed),
        mb(rest.resident),
        blocks.len().saturating_sub(8)
    );
}
