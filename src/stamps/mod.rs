//! Штампи: PDF-шаблони, вхідний номер і розміщення на першій сторінці (`STAMP_SPEC.md`).

pub mod ap_embedder;
pub mod font;
pub mod ink_finder;
pub mod panel;
pub mod standing;

use crate::config;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// `x0, y0, x1, y1` у пунктах, вісь Y знизу вгору, як у PDF.
pub type Rect = [f32; 4];

/// Базова сторінка, на якій намальовано шаблони.
pub const A4: [f32; 2] = [595.2, 841.92];

/// Тут лежать шаблони.
pub fn dir() -> PathBuf {
    config::user_dir().join("stamps")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Slot {
    Kep,
    NoKep,
    /// Документ сформовано в «Електронному суді».
    ECourt,
    Incoming,
    IncomingEmail,
}

impl Slot {
    pub const ALL: [Self; 5] = [Self::Kep, Self::NoKep, Self::ECourt, Self::Incoming, Self::IncomingEmail];
    pub const TOP: [Self; 3] = [Self::Kep, Self::NoKep, Self::ECourt];
    pub const BOTTOM: [Self; 2] = [Self::Incoming, Self::IncomingEmail];

    pub fn name(self) -> &'static str {
        match self {
            Self::Kep => tr!("КЕП", "Signed (КЕП)"),
            Self::NoKep => tr!("Без КЕП", "Not signed (Без КЕП)"),
            Self::ECourt => tr!("Сформовано в ЕС", "From E-Court (ЕС)"),
            Self::Incoming => tr!("Вх", "Incoming (Вх)"),
            Self::IncomingEmail => tr!("Вх електронна", "By email (Вх)"),
        }
    }

    pub fn is_top(self) -> bool {
        Self::TOP.contains(&self)
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Kep => "kep_top.pdf",
            Self::NoKep => "no_kep_top.pdf",
            Self::ECourt => "ecourt_top.pdf",
            Self::Incoming => "incoming_reg.pdf",
            Self::IncomingEmail => "incoming_email.pdf",
        }
    }

    pub fn path(self) -> PathBuf {
        dir().join(self.file_name())
    }

    /// Лівий верхній кут штампа на А4, якщо шаблон - це сам штамп, а не аркуш із ним.
    /// Місця ті самі, що й у готових файлах, з якими працював старий скрипт.
    pub fn corner(self) -> [f32; 2] {
        match self {
            Self::Kep | Self::ECourt => [11.35, 778.29],
            Self::NoKep => [22.0, 779.64],
            Self::Incoming => [416.89, 80.41],
            Self::IncomingEmail => [418.96, 81.45],
        }
    }

    /// Поруч зі звичайним вхідним штампом верхній у скрипті стоїть трохи нижче.
    pub fn beside(self, bottom: Option<Self>) -> [f32; 2] {
        let lower = matches!(self, Self::Kep | Self::ECourt) && bottom == Some(Self::Incoming);
        if lower { [-1.22, -15.86] } else { [0.0; 2] }
    }

    /// Рядок вхідного номера; верхні штампи його не мають.
    pub fn entry_text(self, number: &str, date: Date) -> Option<String> {
        let width: usize = match self {
            Self::Kep | Self::NoKep | Self::ECourt => return None,
            Self::Incoming => 16,
            Self::IncomingEmail => 8,
        };
        let spaces = " ".repeat(width.saturating_sub(number.chars().count() * 2));
        let Date { day, month, year } = date;
        Some(format!("{number}/{:02}-Вх{spaces}\"{day:02}\"  {month:02}  {year:04} р.", year % 100))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Date {
    pub day: u16,
    pub month: u16,
    pub year: u16,
}

impl Date {
    pub fn today() -> Self {
        // SAFETY: функція лише повертає місцевий час.
        let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        Self { day: now.wDay, month: now.wMonth, year: now.wYear }
    }

    /// `24.12.2026`; роздільником може бути й коса риска, дефіс чи пробіл, рік - двозначним.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<&str> =
            text.split(|c: char| ['.', '/', '-', ','].contains(&c) || c.is_whitespace()).filter(|p| !p.is_empty()).collect();
        let [day, month, year] = parts[..] else { return None };
        if parts.iter().any(|p| !p.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        let year = match year.len() {
            2 => 2000 + year.parse::<u16>().ok()?,
            4 => year.parse().ok()?,
            _ => return None,
        };
        let (day, month) = (day.parse().ok()?, month.parse().ok()?);
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1..=12 => 31,
            _ => return None,
        };
        (1..=days).contains(&day).then_some(Self { day, month, year })
    }
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02}.{:02}.{:04}", self.day, self.month, self.year)
    }
}

/// Сітка сторінки в одиницях шаблону: книжкова сторінка будь-якого розміру - це А4.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub size: [f32; 2],
    /// Пунктів сторінки в одиниці сітки.
    pub scale: [f32; 2],
}

/// Сильніше розтягнутий штамп уже помітно спотворений.
const MAX_STRETCH: f32 = 1.2;

impl Grid {
    /// `size` - розмір сторінки, як її видно.
    pub fn of([w, h]: [f32; 2]) -> Self {
        let scale = if w > h {
            [(w / A4[1]).min(h / A4[0]); 2]
        } else {
            let [x, y] = [w / A4[0], h / A4[1]];
            if x.max(y) / x.min(y) <= MAX_STRETCH { [x, y] } else { [x.min(y); 2] }
        };
        Self { size: [w / scale[0], h / scale[1]], scale }
    }

    /// Звичайне місце штампа: на сторінці іншої форми зберігає відступи від найближчих країв.
    pub fn home(self, r: Rect) -> Rect {
        let shift = |axis: usize| if r[axis] + r[axis + 2] > A4[axis] { self.size[axis] - A4[axis] } else { 0.0 };
        self.clamp(moved(r, [shift(0), shift(1)]))
    }

    /// Повертає прямокутник у межі сторінки.
    pub fn clamp(self, r: Rect) -> Rect {
        let fix = |axis: usize| {
            let length = r[axis + 2] - r[axis];
            r[axis].min(self.size[axis] - length).max(0.0) - r[axis]
        };
        moved(r, [fix(0), fix(1)])
    }

    /// Прямокутник у пунктах видимої сторінки, вісь Y згори вниз.
    pub fn to_view(self, r: Rect) -> Rect {
        let [x, y] = self.scale;
        [r[0] * x, (self.size[1] - r[3]) * y, r[2] * x, (self.size[1] - r[1]) * y]
    }
}

/// Зсув на видимій сторінці (вісь Y згори вниз) у координатах PDF і навпаки: в обидва боки формула та сама.
/// `turn` - скільки чвертей за годинниковою стрілкою повернуто сторінку.
pub fn across(turn: u8, [x, y]: [f32; 2]) -> [f32; 2] {
    match turn % 4 {
        0 => [x, -y],
        1 => [y, x],
        2 => [-x, y],
        _ => [-y, -x],
    }
}

pub fn moved(r: Rect, [dx, dy]: [f32; 2]) -> Rect {
    [r[0] + dx, r[1] + dy, r[2] + dx, r[3] + dy]
}

pub fn union(a: Rect, b: Rect) -> Rect {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// Штамп, готовий до вшивання.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Placed {
    pub slot: Slot,
    pub text: Option<String>,
    /// Калібрування рядка номера в міліметрах: праворуч і вниз.
    pub shift: [f32; 2],
    /// Лівий нижній кут на сітці сторінки.
    pub at: [f32; 2],
}

/// Усе, що треба вшити в документ під час збереження.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stamping {
    pub number: String,
    pub stamps: Vec<Placed>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_text_follows_the_spec() {
        let date = Date { day: 24, month: 12, year: 2026 };
        let text = |slot: Slot, number| slot.entry_text(number, date).unwrap();
        assert_eq!(text(Slot::Incoming, "14528"), "14528/26-Вх      \"24\"  12  2026 р.");
        assert_eq!(text(Slot::IncomingEmail, "528"), "528/26-Вх  \"24\"  12  2026 р.");
        assert_eq!(text(Slot::IncomingEmail, "14528"), "14528/26-Вх\"24\"  12  2026 р.");
        assert_eq!(text(Slot::Incoming, "123456789"), "123456789/26-Вх\"24\"  12  2026 р.");
        assert!(Slot::Kep.entry_text("1", date).is_none());
        let early = Date { day: 5, month: 3, year: 2005 };
        assert_eq!(Slot::Incoming.entry_text("1234567", early).unwrap(), "1234567/05-Вх  \"05\"  03  2005 р.");
    }

    #[test]
    fn dates_are_checked() {
        let date = |day, month, year| Some(Date { day, month, year });
        assert_eq!(Date::parse("24.12.2026"), date(24, 12, 2026));
        assert_eq!(Date::parse(" 1/2/26 "), date(1, 2, 2026));
        assert_eq!(Date::parse("29.02.2028"), date(29, 2, 2028));
        for bad in ["29.02.2026", "31.04.2026", "0.1.2026", "1.13.2026", "1.1", "1.1.226", "a.b.2026", "+1.1.2026", ""] {
            assert_eq!(Date::parse(bad), None, "{bad}");
        }
        let today = Date::today();
        assert_eq!(Date::parse(&today.to_string()), Some(today));
    }

    #[test]
    fn grid_scales_and_keeps_margins() {
        let near = |a: Rect, b: Rect| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01);
        let r = [390.0, 30.0, 580.0, 90.0];
        assert!(near(Grid::of(A4).home(r), r));
        // Книжкова А3 - та сама сітка, удвічі більша за площею.
        let a3 = Grid::of([841.92, 1190.4]);
        assert!(near(a3.home(r), r));
        assert!((a3.scale[0] - 1.4145).abs() < 0.001);
        // Альбомна А4: нижній штамп біля правого краю, верхній - біля верхнього.
        let wide = Grid::of([A4[1], A4[0]]);
        assert_eq!(wide.scale, [1.0, 1.0]);
        assert!(near(wide.home(r), moved(r, [A4[1] - A4[0], 0.0])));
        let top = [20.0, 700.0, 220.0, 800.0];
        assert!(near(wide.home(top), moved(top, [0.0, A4[0] - A4[1]])));
        assert!(near(wide.to_view(wide.home(top)), [20.0, 41.92, 220.0, 141.92]));
        // Вузький чек: штамп не спотворюється й лишається на сторінці.
        let receipt = Grid::of([226.0, 850.0]);
        assert_eq!(receipt.scale[0], receipt.scale[1]);
        let home = receipt.home(r);
        assert!(home[0] >= 0.0 && home[2] <= receipt.size[0] + 0.01);
    }
}
