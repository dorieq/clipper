//! Кольцевой буфер сжатых пакетов.
//!
//! Байты лежат в одном заранее выделенном массиве и пишутся по кругу,
//! поэтому память не растёт со временем и нет мелких выделений на каждый кадр.
//! Старые пакеты вытесняются по времени и по месту.

use std::collections::VecDeque;

#[derive(Clone, Copy, Debug)]
pub struct PacketInfo {
    /// Смещение первого байта в массиве.
    offset: usize,
    pub len: usize,
    /// Время кадра в единицах по 100 нс.
    pub time: i64,
    pub duration: i64,
    /// С ключевого кадра можно начать воспроизведение.
    pub key: bool,
}

pub struct Ring {
    data: Vec<u8>,
    /// Куда писать следующий пакет.
    head: usize,
    /// Сколько байт занято живыми пакетами.
    used: usize,
    packets: VecDeque<PacketInfo>,
    /// Сколько последних секунд хранить (в единицах по 100 нс).
    window: i64,
    /// Пакеты, вытесненные из-за нехватки места раньше срока.
    pub evicted_early: u64,
}

/// Снимок куска буфера, готовый к записи в файл.
pub struct Clip {
    pub data: Vec<u8>,
    /// Пакеты в порядке записи; `offset` считается от начала `data`.
    pub packets: Vec<ClipPacket>,
}

#[derive(Clone, Copy, Debug)]
pub struct ClipPacket {
    pub offset: usize,
    pub len: usize,
    pub time: i64,
    pub duration: i64,
    pub key: bool,
}

impl Ring {
    pub fn new(capacity_bytes: usize, window_secs: u32) -> Self {
        Self {
            // Нули от системы: страницы займут память только после записи в них.
            data: vec![0; capacity_bytes],
            head: 0,
            used: 0,
            packets: VecDeque::new(),
            window: window_secs as i64 * 10_000_000,
            evicted_early: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.data.len()
    }

    pub fn used(&self) -> usize {
        self.used
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    /// Сколько времени сейчас покрывает буфер, в секундах.
    pub fn span_secs(&self) -> f64 {
        match (self.packets.front(), self.packets.back()) {
            (Some(a), Some(b)) => (b.time + b.duration - a.time) as f64 / 10_000_000.0,
            _ => 0.0,
        }
    }

    /// Добавляет пакет. Возвращает `false`, если пакет больше всего буфера.
    pub fn push(&mut self, bytes: &[u8], time: i64, duration: i64, key: bool) -> bool {
        let cap = self.data.len();
        if bytes.len() > cap {
            return false;
        }
        self.evict_old(time);
        while self.used + bytes.len() > cap {
            self.pop_front();
            self.evicted_early += 1;
        }

        let first = bytes.len().min(cap - self.head);
        self.data[self.head..self.head + first].copy_from_slice(&bytes[..first]);
        self.data[..bytes.len() - first].copy_from_slice(&bytes[first..]);
        self.packets.push_back(PacketInfo { offset: self.head, len: bytes.len(), time, duration, key });
        self.head = (self.head + bytes.len()) % cap;
        self.used += bytes.len();
        true
    }

    /// Возвращает системе память под свободной частью массива.
    ///
    /// Запись идёт по кругу, поэтому со временем оказываются тронутыми все
    /// страницы массива, хотя живых данных в нём меньше: вместимость берётся
    /// с запасом. Содержимое свободной части никому не нужно, так что её
    /// страницы можно отдать; при следующей записи система выдаст новые.
    pub fn release_free(&mut self) {
        const PAGE: usize = 4096;
        let cap = self.data.len();
        let free = cap - self.used;
        if free < PAGE * 2 {
            return;
        }
        // Свободная часть начинается с места следующей записи и может
        // переходить через конец массива: тогда это два куска.
        let first = free.min(cap - self.head);
        let base = self.data.as_mut_ptr() as usize;
        for (offset, len) in [(self.head, first), (0, free - first)] {
            // Только целые страницы, полностью лежащие в свободном куске.
            let start = (base + offset).div_ceil(PAGE) * PAGE;
            let end = (base + offset + len) / PAGE * PAGE;
            if end > start {
                unsafe {
                    let pages = std::slice::from_raw_parts_mut(start as *mut u8, end - start);
                    windows::Win32::System::Memory::DiscardVirtualMemory(pages);
                }
            }
        }
    }

    fn pop_front(&mut self) {
        if let Some(p) = self.packets.pop_front() {
            self.used -= p.len;
        }
    }

    /// Выбрасывает целые группы кадров, которые уже не нужны: оставляет
    /// последний ключевой кадр не позже начала окна, чтобы клип полной длины
    /// всегда мог с него начаться.
    fn evict_old(&mut self, now: i64) {
        let start = now - self.window;
        loop {
            // Второй по счёту ключевой кадр: если и он не позже начала окна,
            // первая группа целиком лишняя.
            let next_key = self.packets.iter().skip(1).position(|p| p.key).map(|i| i + 1);
            match next_key {
                Some(i) if self.packets[i].time <= start => {
                    for _ in 0..i {
                        self.pop_front();
                    }
                }
                _ => break,
            }
        }
    }

    /// То же, что `snapshot_at`, но «сейчас» — время последнего пакета.
    #[cfg(test)]
    pub fn snapshot(&self, secs: u32) -> Option<Clip> {
        self.snapshot_at(self.packets.back()?.time, secs)
    }

    /// Копирует последние `secs` секунд перед моментом `now`, начиная с
    /// ключевого кадра. Если экран долго не менялся, ключевой кадр может
    /// оказаться намного старше начала окна — он всё равно нужен, чтобы
    /// было что показывать. Возвращает `None`, если ключевых кадров ещё нет.
    pub fn snapshot_at(&self, now: i64, secs: u32) -> Option<Clip> {
        let start = now - secs as i64 * 10_000_000;
        let keys = || self.packets.iter().enumerate().filter(|(_, p)| p.key);
        // Последний ключевой кадр не позже нужного начала, иначе самый ранний.
        let first = keys()
            .take_while(|(_, p)| p.time <= start)
            .last()
            .or_else(|| keys().next())?
            .0;

        Some(self.copy(self.packets.iter().skip(first)))
    }

    /// Копирует пакеты, начавшиеся в промежутке `from..to` (для звука, где
    /// начать можно с любого пакета).
    pub fn snapshot_range(&self, from: i64, to: i64) -> Clip {
        self.copy(self.packets.iter().filter(|p| p.time >= from && p.time < to))
    }

    fn copy<'a>(&self, chosen: impl Iterator<Item = &'a PacketInfo> + Clone) -> Clip {
        let total: usize = chosen.clone().map(|p| p.len).sum();
        let mut data = Vec::with_capacity(total);
        let mut packets = Vec::new();
        let cap = self.data.len();
        for p in chosen {
            let offset = data.len();
            let head = p.len.min(cap - p.offset);
            data.extend_from_slice(&self.data[p.offset..p.offset + head]);
            data.extend_from_slice(&self.data[..p.len - head]);
            packets.push(ClipPacket { offset, len: p.len, time: p.time, duration: p.duration, key: p.key });
        }
        Clip { data, packets }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: i64 = 10_000_000;

    /// Пакет из одинаковых байтов, чтобы проверять целостность после чтения.
    fn push(ring: &mut Ring, index: u8, len: usize, time: i64, key: bool) -> bool {
        ring.push(&vec![index; len], time, SEC / 10, key)
    }

    fn check(clip: &Clip) {
        for p in &clip.packets {
            let bytes = &clip.data[p.offset..p.offset + p.len];
            assert!(bytes.iter().all(|&b| b == bytes[0]), "пакет перемешан с соседним");
        }
    }

    #[test]
    fn releasing_free_space_keeps_live_packets() {
        // Массив в мегабайт, пакеты по 37 КБ: свободная часть всё время
        // переезжает и регулярно переходит через конец массива.
        let mut ring = Ring::new(1 << 20, 2);
        for i in 0..400u32 {
            assert!(push(&mut ring, (i % 251) as u8, 37_000, i as i64 * SEC / 10, i % 5 == 0));
            ring.release_free();
            if i % 7 == 0 {
                let clip = ring.snapshot(2).unwrap();
                check(&clip);
                let last = clip.packets.last().unwrap();
                assert_eq!(clip.data[last.offset], (i % 251) as u8);
                assert_eq!(clip.data[last.offset + last.len - 1], (i % 251) as u8);
            }
        }
        assert!(ring.used() < ring.capacity());
    }

    #[test]
    fn wraps_around_without_corruption() {
        let mut ring = Ring::new(1000, 100);
        for i in 0..50u8 {
            assert!(push(&mut ring, i, 130, i as i64 * SEC / 10, i % 5 == 0));
            assert!(ring.used() <= ring.capacity());
        }
        let clip = ring.snapshot(100).unwrap();
        check(&clip);
        assert!(clip.packets[0].key);
        // Последний пакет на месте и не повреждён.
        let last = clip.packets.last().unwrap();
        assert_eq!(clip.data[last.offset], 49);
        assert!(ring.evicted_early > 0);
    }

    #[test]
    fn keeps_a_keyframe_at_or_before_window_start() {
        let mut ring = Ring::new(1_000_000, 3);
        // Ключевой кадр каждую секунду, 10 кадров в секунду, 20 секунд.
        for i in 0..200 {
            push(&mut ring, i as u8, 100, i * SEC / 10, i % 10 == 0);
        }
        let clip = ring.snapshot(3).unwrap();
        check(&clip);
        let first = clip.packets[0];
        let last = *clip.packets.last().unwrap();
        assert!(first.key);
        assert!(first.time <= last.time - 3 * SEC, "клип короче запрошенного");
        assert!(first.time > last.time - 5 * SEC, "старые группы не вытеснены");
        // В самом буфере не копится больше окна плюс одна группа.
        assert!(ring.span_secs() < 4.2);
    }

    #[test]
    fn snapshot_starts_at_first_keyframe_when_buffer_is_short() {
        let mut ring = Ring::new(10_000, 30);
        push(&mut ring, 1, 100, 0, false); // хвост чужой группы
        push(&mut ring, 2, 100, SEC / 10, true);
        push(&mut ring, 3, 100, 2 * SEC / 10, false);
        let clip = ring.snapshot(30).unwrap();
        assert_eq!(clip.packets.len(), 2);
        assert_eq!(clip.data[0], 2);
    }

    #[test]
    fn still_screen_keeps_old_keyframe_for_later_clip() {
        let mut ring = Ring::new(10_000, 10);
        push(&mut ring, 1, 100, 0, true);
        push(&mut ring, 2, 100, SEC, false);
        // Экран замер: через минуту клип всё ещё может начаться с этих кадров.
        let clip = ring.snapshot_at(60 * SEC, 10).unwrap();
        assert_eq!(clip.packets.len(), 2);
        assert_eq!(clip.packets[0].time, 0);
    }

    #[test]
    fn range_snapshot_takes_only_packets_inside() {
        let mut ring = Ring::new(600, 100);
        for i in 0..20u8 {
            push(&mut ring, i, 100, i as i64 * SEC, true);
        }
        // Буфер успел провернуться: в нём последние шесть пакетов (14..=19).
        let clip = ring.snapshot_range(16 * SEC, 19 * SEC);
        check(&clip);
        let firsts: Vec<u8> = clip.packets.iter().map(|p| clip.data[p.offset]).collect();
        assert_eq!(firsts, vec![16, 17, 18]);
        assert!(ring.snapshot_range(100 * SEC, 200 * SEC).packets.is_empty());
    }

    #[test]
    fn no_keyframe_means_no_clip() {
        let mut ring = Ring::new(10_000, 30);
        assert!(ring.snapshot(30).is_none());
        push(&mut ring, 1, 100, 0, false);
        assert!(ring.snapshot(30).is_none());
    }

    #[test]
    fn rejects_packet_larger_than_buffer() {
        let mut ring = Ring::new(100, 30);
        assert!(!push(&mut ring, 1, 101, 0, true));
        assert_eq!(ring.len(), 0);
    }
}
