//! JBIG2 (ITU-T T.88) без втрат: одна ділянка «generic region», арифметичне кодування точка за точкою.
//!
//! Режим зі словником символів навмисно не використовується: він здатен підмінити схожу літеру чи цифру.

/// Стан кодера: ймовірність, наступний стан після частого й рідкісного символу, чи міняти їх місцями.
type State = (u16, u8, u8, bool);

const STATES: [State; 47] = {
    const fn s(q: u16, more: u8, less: u8, switch: bool) -> State {
        (q, more, less, switch)
    }
    [
        s(0x5601, 1, 1, true), s(0x3401, 2, 6, false), s(0x1801, 3, 9, false), s(0x0AC1, 4, 12, false),
        s(0x0521, 5, 29, false), s(0x0221, 38, 33, false), s(0x5601, 7, 6, true), s(0x5401, 8, 14, false),
        s(0x4801, 9, 14, false), s(0x3801, 10, 14, false), s(0x3001, 11, 17, false), s(0x2401, 12, 18, false),
        s(0x1C01, 13, 20, false), s(0x1601, 29, 21, false), s(0x5601, 15, 14, true), s(0x5401, 16, 14, false),
        s(0x5101, 17, 15, false), s(0x4801, 18, 16, false), s(0x3801, 19, 17, false), s(0x3401, 20, 18, false),
        s(0x3001, 21, 19, false), s(0x2801, 22, 19, false), s(0x2401, 23, 20, false), s(0x2201, 24, 21, false),
        s(0x1C01, 25, 22, false), s(0x1801, 26, 23, false), s(0x1601, 27, 24, false), s(0x1401, 28, 25, false),
        s(0x1201, 29, 26, false), s(0x1101, 30, 27, false), s(0x0AC1, 31, 28, false), s(0x09C1, 32, 29, false),
        s(0x08A1, 33, 30, false), s(0x0521, 34, 31, false), s(0x0441, 35, 32, false), s(0x02A1, 36, 33, false),
        s(0x0221, 37, 34, false), s(0x0141, 38, 35, false), s(0x0111, 39, 36, false), s(0x0085, 40, 37, false),
        s(0x0049, 41, 38, false), s(0x0025, 42, 39, false), s(0x0015, 43, 40, false), s(0x0009, 44, 41, false),
        s(0x0005, 45, 42, false), s(0x0001, 45, 43, false), s(0x5601, 46, 46, false),
    ]
};

/// Арифметичний кодер MQ (додаток E стандарту).
struct Coder {
    /// Перший байт службовий, у результат не потрапляє.
    out: Vec<u8>,
    a: u32,
    c: u32,
    count: u8,
}

impl Coder {
    fn encode(&mut self, context: &mut (u8, bool), bit: bool) {
        let (q, more, less, switch) = STATES[context.0 as usize];
        let q = u32::from(q);
        self.a -= q;
        if bit == context.1 {
            if self.a & 0x8000 != 0 {
                self.c += q;
                return;
            }
            if self.a < q {
                self.a = q;
            } else {
                self.c += q;
            }
            context.0 = more;
        } else {
            if self.a < q {
                self.c += q;
            } else {
                self.a = q;
            }
            context.1 ^= switch;
            context.0 = less;
        }
        loop {
            self.a <<= 1;
            self.c <<= 1;
            self.count -= 1;
            if self.count == 0 {
                self.byte_out();
            }
            if self.a & 0x8000 != 0 {
                break;
            }
        }
    }

    fn byte_out(&mut self) {
        let last = self.out.last_mut().expect("перший байт є завжди");
        if *last != 0xFF && self.c & 0x800_0000 != 0 {
            // Перенос у вже записаний байт.
            *last += 1;
            self.c &= 0x7FF_FFFF;
        }
        if *last == 0xFF {
            self.out.push((self.c >> 20) as u8);
            self.c &= 0xF_FFFF;
            self.count = 7;
        } else {
            self.out.push((self.c >> 19) as u8);
            self.c &= 0x7_FFFF;
            self.count = 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        let top = self.c + self.a;
        self.c |= 0xFFFF;
        if self.c >= top {
            self.c -= 0x8000;
        }
        for _ in 0..2 {
            self.c <<= self.count;
            self.byte_out();
        }
        if self.out.last() == Some(&0xFF) {
            self.out.pop();
        }
        self.out.extend([0xFF, 0xAC]);
        self.out
    }
}

fn segment(out: &mut Vec<u8>, number: u32, kind: u8, data: &[u8]) {
    out.extend(number.to_be_bytes());
    // Без посилань на інші сегменти, сторінка 1.
    out.extend([kind, 0, 1]);
    out.extend((data.len() as u32).to_be_bytes());
    out.extend(data);
}

/// `ink[y * width + x]` - чорна точка. Результат - потік для фільтра `/JBIG2Decode`.
pub fn encode(ink: &[bool], width: usize) -> Vec<u8> {
    let height = ink.len() / width;
    let mut coder = Coder { out: vec![0], a: 0x8000, c: 0, count: 12 };
    let mut contexts = vec![(0u8, false); 1 << 16];
    let blank = vec![false; width];
    let row = |y: Option<usize>| y.map_or(&blank[..], |y| &ink[y * width..(y + 1) * width]);
    for y in 0..height {
        let (above2, above, now) = (row(y.checked_sub(2)), row(y.checked_sub(1)), row(Some(y)));
        let at = |line: &[bool], x: usize| u32::from(line.get(x).copied().unwrap_or(false));
        // Сусіди: 5 точок двома рядками вище, 7 - рядком вище, 4 - ліворуч.
        let mut top = at(above2, 0) << 1 | at(above2, 1);
        let mut middle = at(above, 0) << 2 | at(above, 1) << 1 | at(above, 2);
        let mut left = 0;
        for (x, bit) in now.iter().enumerate() {
            top = (top << 1 | at(above2, x + 2)) & 0x1F;
            middle = (middle << 1 | at(above, x + 3)) & 0x7F;
            coder.encode(&mut contexts[(top << 11 | middle << 4 | left) as usize], *bit);
            left = (left << 1 | u32::from(*bit)) & 0xF;
        }
    }
    let size = [(width as u32).to_be_bytes(), (height as u32).to_be_bytes()].concat();
    let mut page = size.clone();
    // Роздільність невідома, сторінка без втрат, без смуг.
    page.extend([0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]);
    let mut region = size;
    // Зміщення 0,0; шаблон 0 зі звичайним розташуванням адаптивних точок.
    region.extend([0; 10]);
    region.extend([3, 0xFF, 0xFD, 0xFF, 2, 0xFE, 0xFE, 0xFE]);
    region.extend(&coder.finish()[1..]);
    let mut out = Vec::with_capacity(region.len() + 64);
    segment(&mut out, 0, 48, &page);
    segment(&mut out, 1, 39, &region);
    out
}
