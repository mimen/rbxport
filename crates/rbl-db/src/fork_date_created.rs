//! Date Created as an editable field (fork). Milad's library uses it for the
//! date a track was discovered, so a write takes only a real calendar date.

use crate::{DbError, Result};

/// Refuses anything but a calendar date spelled `YYYY-MM-DD`.
pub(crate) fn check(value: &str) -> Result<()> {
    let refused = || DbError::WriteRefused(format!("{value:?} is not a date in the form YYYY-MM-DD"));
    let b = value.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return Err(refused());
    }
    let number = |range: std::ops::Range<usize>| {
        let part = &value[range];
        part.bytes().all(|c| c.is_ascii_digit()).then(|| part.parse::<u32>().ok()).flatten()
    };
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return Err(refused());
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return Err(refused()),
    };
    if year == 0 || day == 0 || day > last {
        return Err(refused());
    }
    Ok(())
}
