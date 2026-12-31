//! Java-compatible rendering of `float` and `double` values
//! (`Float.toString` / `Double.toString`), following the decimal selection and
//! formatting rules of the Java API specification.

use std::cmp::Ordering;

/// Renders a double the way `Double.toString` does.
pub(crate) fn format_java_double(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }
    let negative = value.is_sign_negative();
    let magnitude = value.abs();
    let bits = magnitude.to_bits();
    let exponent_bits = ((bits >> 52) & 0x7ff) as i32;
    let mantissa = bits & ((1u64 << 52) - 1);
    let (m, e) = if exponent_bits == 0 {
        (mantissa, -1074)
    } else {
        ((1u64 << 52) | mantissa, exponent_bits - 1075)
    };
    let power_of_two = exponent_bits > 1 && mantissa == 0;
    let shortest = format!("{magnitude:e}");
    format_finite(negative, m, e, power_of_two, &shortest)
}

/// Renders a float the way `Float.toString` does.
pub(crate) fn format_java_float(value: f32) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }
    let negative = value.is_sign_negative();
    let magnitude = value.abs();
    let bits = magnitude.to_bits();
    let exponent_bits = ((bits >> 23) & 0xff) as i32;
    let mantissa = (bits & ((1u32 << 23) - 1)) as u64;
    let (m, e) = if exponent_bits == 0 {
        (mantissa, -149)
    } else {
        ((1u64 << 23) | mantissa, exponent_bits - 150)
    };
    let power_of_two = exponent_bits > 1 && mantissa == 0;
    let shortest = format!("{magnitude:e}");
    format_finite(negative, m, e, power_of_two, &shortest)
}

/// Renders a double the way `Double.toHexString` does (for client hex format).
pub(crate) fn format_java_double_hex(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    let negative = value.is_sign_negative();
    let bits = value.abs().to_bits();
    if bits == 0 {
        return if negative {
            "-0x0.0p0".to_owned()
        } else {
            "0x0.0p0".to_owned()
        };
    }
    let exponent_bits = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1u64 << 52) - 1);
    let (leading, exponent) = if exponent_bits == 0 {
        (0, -1022)
    } else {
        (1, exponent_bits - 1023)
    };
    let raw = format!("{fraction:013x}");
    let trimmed = raw.trim_end_matches('0');
    let fraction_text = if trimmed.is_empty() { "0" } else { trimmed };
    format!(
        "{}0x{}.{}p{}",
        if negative { "-" } else { "" },
        leading,
        fraction_text,
        exponent
    )
}

/// Renders a float the way `Float.toHexString` does (for client hex format).
pub(crate) fn format_java_float_hex(value: f32) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    let negative = value.is_sign_negative();
    let bits = value.abs().to_bits();
    if bits == 0 {
        return if negative {
            "-0x0.0p0".to_owned()
        } else {
            "0x0.0p0".to_owned()
        };
    }
    let exponent_bits = ((bits >> 23) & 0xff) as i32;
    let fraction = bits & ((1u32 << 23) - 1);
    let (leading, exponent) = if exponent_bits == 0 {
        (0, -126)
    } else {
        (1, exponent_bits - 127)
    };
    let scaled = (fraction << 1) & 0x00ff_ffff;
    let raw = format!("{scaled:06x}");
    let trimmed = raw.trim_end_matches('0');
    let fraction_text = if trimmed.is_empty() { "0" } else { trimmed };
    format!(
        "{}0x{}.{}p{}",
        if negative { "-" } else { "" },
        leading,
        fraction_text,
        exponent
    )
}

fn format_finite(negative: bool, m: u64, e: i32, power_of_two: bool, shortest: &str) -> String {
    let m_big = Big::from_u64(m);
    let (low_num, low_exp, high_num, high_exp) = if power_of_two {
        let mut low = m_big.mul_small_copy(4);
        low.sub_small(1);
        let mut high = m_big.mul_small_copy(2);
        high.add_small(1);
        (low, e - 2, high, e - 1)
    } else {
        let mut low = m_big.mul_small_copy(2);
        low.sub_small(1);
        let mut high = m_big.mul_small_copy(2);
        high.add_small(1);
        (low, e - 1, high, e - 1)
    };
    let inclusive = m % 2 == 0;
    let rust_shortest = parse_shortest(shortest);
    let p = rust_shortest.digits_len();
    let mut floor_e = p as i32 - 1 + rust_shortest.i;
    let one = Big::from_u64(1);
    while cmp_dec_dyadic(&one, floor_e, &m_big, e) == Ordering::Greater {
        floor_e -= 1;
    }
    while cmp_dec_dyadic(&one, floor_e + 1, &m_big, e) != Ordering::Greater {
        floor_e += 1;
    }
    let mut candidates: Vec<Dec> = Vec::new();
    let push_candidate = |dec: Dec, candidates: &mut Vec<Dec>| {
        if candidates
            .iter()
            .any(|existing| existing.s == dec.s && existing.i == dec.i)
        {
            return;
        }
        let low_cmp = cmp_dec_dyadic(&dec.s, dec.i, &low_num, low_exp);
        let high_cmp = cmp_dec_dyadic(&dec.s, dec.i, &high_num, high_exp);
        let above_low = low_cmp == Ordering::Greater || (inclusive && low_cmp == Ordering::Equal);
        let below_high = high_cmp == Ordering::Less || (inclusive && high_cmp == Ordering::Equal);
        if above_low && below_high {
            candidates.push(dec);
        }
    };
    if p == 1 {
        for length in [1i32, 2i32] {
            let scale = floor_e - length + 1;
            let q = floor_scaled(&m_big, e, scale);
            for add in [0u32, 1u32] {
                let mut s = q.clone();
                if add == 1 {
                    s.add_small(1);
                }
                if let Some(dec) = Dec::normalized(s, scale) {
                    if (1..=2).contains(&(dec.digits_len() as i32)) {
                        push_candidate(dec, &mut candidates);
                    }
                }
            }
        }
    } else {
        let scale = floor_e - p as i32 + 1;
        let q = floor_scaled(&m_big, e, scale);
        for add in [0u32, 1u32] {
            let mut s = q.clone();
            if add == 1 {
                s.add_small(1);
            }
            if let Some(dec) = Dec::normalized(s, scale) {
                if dec.digits_len() == p {
                    push_candidate(dec, &mut candidates);
                }
            }
        }
    }
    if candidates.is_empty() {
        candidates.push(rust_shortest);
    }
    let mut best = candidates[0].clone();
    for candidate in candidates.iter().skip(1) {
        if closer(candidate, &best, &m_big, e) == Ordering::Less {
            best = candidate.clone();
        }
    }
    format_decimal(negative, &best)
}

fn parse_shortest(text: &str) -> Dec {
    let text = text.strip_prefix('-').unwrap_or(text);
    let (mantissa, exponent_text) = text.split_once('e').unwrap_or((text, "0"));
    let exponent: i32 = exponent_text.parse().unwrap_or(0);
    let mut digits = String::new();
    for ch in mantissa.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        }
    }
    let mut s = Big::from_digits(&digits);
    let mut i = exponent - (digits.len() as i32 - 1);
    loop {
        if s.is_zero() || !s.last_digit_is_zero() {
            break;
        }
        s.div_rem_u64(10);
        i += 1;
    }
    Dec { s, i }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Dec {
    /// Significand, not a multiple of ten.
    s: Big,
    /// Decimal exponent: value = s * 10^i.
    i: i32,
}

impl Dec {
    fn normalized(mut s: Big, mut i: i32) -> Option<Self> {
        if s.is_zero() {
            return None;
        }
        while s.last_digit_is_zero() {
            if s.divisible_by_10() {
                s.div_rem_u64(10);
                i += 1;
            } else {
                break;
            }
        }
        Some(Dec { s, i })
    }

    fn digits_len(&self) -> usize {
        self.s.to_digits().len()
    }

    fn is_even(&self) -> bool {
        self.s.is_even()
    }
}

/// Returns Less when `a` is closer to m than `b`.
fn closer(a: &Dec, b: &Dec, m: &Big, e: i32) -> Ordering {
    if a.s == b.s && a.i == b.i {
        return Ordering::Equal;
    }
    let a_cmp = cmp_dec_dyadic(&a.s, a.i, m, e);
    let b_cmp = cmp_dec_dyadic(&b.s, b.i, m, e);
    if a_cmp == Ordering::Equal {
        return Ordering::Less;
    }
    if b_cmp == Ordering::Equal {
        return Ordering::Greater;
    }
    let a_below = a_cmp == Ordering::Less;
    let b_below = b_cmp == Ordering::Less;
    if a_below && b_below {
        // Larger decimal is closer when both are below m.
        return cmp_dec_dec(a, b).reverse();
    }
    if !a_below && !b_below {
        // Smaller decimal is closer when both are above m.
        return cmp_dec_dec(a, b);
    }
    let (lower, higher) = if a_below { (a, b) } else { (b, a) };
    let midpoint = midpoint_decimal(lower, higher);
    let mid_cmp = cmp_dec_dyadic(&midpoint.s, midpoint.i, m, e);
    if mid_cmp == Ordering::Equal {
        let chosen = if lower.is_even() {
            Ordering::Less
        } else if higher.is_even() {
            Ordering::Greater
        } else {
            Ordering::Less
        };
        if a == lower {
            return chosen;
        } else {
            return match chosen {
                Ordering::Less => Ordering::Greater,
                Ordering::Greater => Ordering::Less,
                other => other,
            };
        }
    }
    // If midpoint > m, the lower decimal is closer; otherwise higher is closer.
    let lower_is_closer = mid_cmp == Ordering::Greater;
    if (a == lower) == lower_is_closer {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn midpoint_decimal(lower: &Dec, higher: &Dec) -> Dec {
    let min_i = lower.i.min(higher.i);
    let mut sum = lower.s.clone();
    if lower.i > min_i {
        sum.mul_pow10((lower.i - min_i) as u32);
    }
    let mut other = higher.s.clone();
    if higher.i > min_i {
        other.mul_pow10((higher.i - min_i) as u32);
    }
    sum.add(&other);
    sum.mul_small(5);
    Dec {
        s: sum,
        i: min_i - 1,
    }
}

fn format_decimal(negative: bool, dec: &Dec) -> String {
    let digits = dec.s.to_digits();
    let n = digits.len() as i32;
    let i = dec.i;
    let e = n - 1 + i;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if (-3..=6).contains(&e) {
        if i >= 0 {
            out.push_str(&digits);
            for _ in 0..i {
                out.push('0');
            }
            out.push_str(".0");
        } else if n + i > 0 {
            let split = (n + i) as usize;
            out.push_str(&digits[..split]);
            out.push('.');
            out.push_str(&digits[split..]);
        } else {
            out.push_str("0.");
            for _ in 0..-(n + i) {
                out.push('0');
            }
            out.push_str(&digits);
        }
    } else {
        let mut chars = digits.chars();
        if let Some(first) = chars.next() {
            out.push(first);
        }
        out.push('.');
        let rest: String = chars.collect();
        if rest.is_empty() {
            out.push('0');
        } else {
            out.push_str(&rest);
        }
        out.push('E');
        out.push_str(&e.to_string());
    }
    out
}

fn floor_scaled(m: &Big, e: i32, i: i32) -> Big {
    let mut num = m.clone();
    if i < 0 {
        num.mul_pow5((-i) as u32);
    }
    let shift = e - i;
    if shift > 0 {
        num.mul_pow2(shift as u32);
    }
    if i > 0 {
        num.div_pow5(i as u32);
    }
    if shift < 0 {
        num.shr_bits((-shift) as u32);
    }
    num
}

/// Compares decimal `s * 10^i` with dyadic `n * 2^f`.
fn cmp_dec_dyadic(s: &Big, i: i32, n: &Big, f: i32) -> Ordering {
    let mut left = s.clone();
    let mut right = n.clone();
    if i > 0 {
        left.mul_pow5(i as u32);
    } else if i < 0 {
        right.mul_pow5((-i) as u32);
    }
    let min_exp = i.min(f);
    if i > min_exp {
        left.mul_pow2((i - min_exp) as u32);
    }
    if f > min_exp {
        right.mul_pow2((f - min_exp) as u32);
    }
    left.cmp(&right)
}

fn cmp_dec_dec(a: &Dec, b: &Dec) -> Ordering {
    let min_i = a.i.min(b.i);
    let mut left = a.s.clone();
    if a.i > min_i {
        left.mul_pow10((a.i - min_i) as u32);
    }
    let mut right = b.s.clone();
    if b.i > min_i {
        right.mul_pow10((b.i - min_i) as u32);
    }
    left.cmp(&right)
}

const BASE: u64 = 1_000_000_000;
const BIG5_13: u64 = 1_220_703_125; // 5^13

#[derive(Clone, Debug, PartialEq, Eq)]
struct Big {
    /// Little-endian limbs in base 10^9; no trailing zero limbs.
    limbs: Vec<u32>,
}

impl Big {
    fn from_u64(mut value: u64) -> Self {
        let mut limbs = Vec::new();
        while value > 0 {
            limbs.push((value % BASE) as u32);
            value /= BASE;
        }
        Big { limbs }
    }

    fn from_digits(digits: &str) -> Self {
        let mut limbs = Vec::new();
        let bytes = digits.as_bytes();
        let mut end = bytes.len();
        while end > 0 {
            let start = end.saturating_sub(9);
            let part = std::str::from_utf8(&bytes[start..end]).unwrap_or("0");
            let limb: u32 = part.parse().unwrap_or(0);
            limbs.push(limb);
            end = start;
        }
        let mut value = Big { limbs };
        value.normalize();
        value
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_even(&self) -> bool {
        self.limbs.first().map(|limb| limb % 2 == 0).unwrap_or(true)
    }

    fn last_digit_is_zero(&self) -> bool {
        self.limbs
            .first()
            .map(|limb| limb % 10 == 0)
            .unwrap_or(false)
    }

    fn divisible_by_10(&self) -> bool {
        self.last_digit_is_zero()
    }

    fn cmp(&self, other: &Big) -> Ordering {
        if self.limbs.len() != other.limbs.len() {
            return self.limbs.len().cmp(&other.limbs.len());
        }
        for index in (0..self.limbs.len()).rev() {
            if self.limbs[index] != other.limbs[index] {
                return self.limbs[index].cmp(&other.limbs[index]);
            }
        }
        Ordering::Equal
    }

    fn mul_small(&mut self, factor: u32) {
        if factor == 0 || self.limbs.is_empty() {
            self.limbs.clear();
            return;
        }
        let mut carry = 0u64;
        let factor = factor as u64;
        for limb in &mut self.limbs {
            let current = *limb as u64 * factor + carry;
            *limb = (current % BASE) as u32;
            carry = current / BASE;
        }
        while carry > 0 {
            self.limbs.push((carry % BASE) as u32);
            carry /= BASE;
        }
        self.normalize();
    }

    fn mul_small_copy(&self, factor: u32) -> Big {
        let mut copy = self.clone();
        copy.mul_small(factor);
        copy
    }

    fn add_small(&mut self, mut value: u64) {
        let mut index = 0usize;
        while value > 0 {
            if index == self.limbs.len() {
                self.limbs.push(0);
            }
            let sum = self.limbs[index] as u64 + value % BASE;
            self.limbs[index] = (sum % BASE) as u32;
            value = value / BASE + sum / BASE;
            index += 1;
        }
        self.normalize();
    }

    fn sub_small(&mut self, mut value: u64) {
        let mut index = 0usize;
        while value > 0 && index < self.limbs.len() {
            let part = value % BASE;
            value /= BASE;
            if self.limbs[index] as u64 >= part {
                self.limbs[index] -= part as u32;
            } else {
                self.limbs[index] = (self.limbs[index] as u64 + BASE - part) as u32;
                value += 1;
            }
            index += 1;
        }
        self.normalize();
    }

    fn add(&mut self, other: &Big) {
        let mut carry = 0u64;
        let max_len = self.limbs.len().max(other.limbs.len());
        if self.limbs.len() < max_len {
            self.limbs.resize(max_len, 0);
        }
        for index in 0..max_len {
            let other_limb = other.limbs.get(index).copied().unwrap_or(0) as u64;
            let sum = self.limbs[index] as u64 + other_limb + carry;
            self.limbs[index] = (sum % BASE) as u32;
            carry = sum / BASE;
        }
        if carry > 0 {
            self.limbs.push(carry as u32);
        }
        self.normalize();
    }

    fn div_rem_u64(&mut self, divisor: u64) -> u64 {
        let mut remainder = 0u64;
        for index in (0..self.limbs.len()).rev() {
            let current = remainder * BASE + self.limbs[index] as u64;
            self.limbs[index] = (current / divisor) as u32;
            remainder = current % divisor;
        }
        self.normalize();
        remainder
    }

    fn mul_pow5(&mut self, mut power: u32) {
        while power >= 13 {
            self.mul_small(BIG5_13 as u32);
            power -= 13;
        }
        if power > 0 {
            self.mul_small(5u32.pow(power));
        }
    }

    fn div_pow5(&mut self, mut power: u32) {
        while power >= 13 {
            self.div_rem_u64(BIG5_13);
            power -= 13;
        }
        if power > 0 {
            self.div_rem_u64(5u64.pow(power));
        }
    }

    fn mul_pow2(&mut self, mut power: u32) {
        while power >= 29 {
            self.mul_small(1 << 29);
            power -= 29;
        }
        if power > 0 {
            self.mul_small(1u32 << power);
        }
    }

    fn shr_bits(&mut self, mut bits: u32) {
        while bits >= 29 {
            self.div_rem_u64(1u64 << 29);
            bits -= 29;
        }
        if bits > 0 {
            self.div_rem_u64(1u64 << bits);
        }
    }

    fn mul_pow10(&mut self, power: u32) {
        self.mul_pow5(power);
        self.mul_pow2(power);
    }

    fn to_digits(&self) -> String {
        if self.limbs.is_empty() {
            return "0".to_owned();
        }
        let mut out = String::new();
        let mut iter = self.limbs.iter().rev();
        if let Some(first) = iter.next() {
            out.push_str(&first.to_string());
        }
        for limb in iter {
            out.push_str(&format!("{limb:09}"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    /// Before Java 19 `Double.toString` could print more digits than needed
    /// (JDK-4511638), so only newer versions can serve as the reference.
    fn prints_shortest_decimals(java: &std::path::Path) -> bool {
        let Ok(output) = Command::new(java).arg("-version").output() else {
            return false;
        };
        String::from_utf8_lossy(&output.stderr)
            .split('"')
            .nth(1)
            .and_then(|version| version.split(['.', '-']).next()?.parse::<u32>().ok())
            .is_some_and(|major| major >= 19)
    }

    fn java_and_javac() -> Option<(PathBuf, PathBuf)> {
        let suffix = if cfg!(windows) { ".exe" } else { "" };
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(home) = std::env::var("JAVA_HOME") {
            candidates.push(PathBuf::from(home));
        }
        if let Ok(corpus) = std::env::var("IDE_CORPUS") {
            if let Ok(entries) = std::fs::read_dir(PathBuf::from(corpus).join("jdk")) {
                for entry in entries.flatten() {
                    candidates.push(entry.path());
                }
            }
        }
        for root in [
            "C:/Program Files/Amazon Corretto",
            "C:/Program Files/Java",
            "C:/Program Files/Eclipse Adoptium",
            "/usr/lib/jvm",
            "/Library/Java/JavaVirtualMachines",
        ] {
            if let Ok(entries) = std::fs::read_dir(root) {
                for entry in entries.flatten() {
                    candidates.push(entry.path());
                }
            }
        }
        for home in candidates {
            let java = home.join("bin").join(format!("java{suffix}"));
            let javac = home.join("bin").join(format!("javac{suffix}"));
            if java.is_file() && javac.is_file() && prints_shortest_decimals(&java) {
                return Some((java, javac));
            }
        }
        let java = PathBuf::from(format!("java{suffix}"));
        let javac = PathBuf::from(format!("javac{suffix}"));
        if prints_shortest_decimals(&java) {
            return Some((java, javac));
        }
        None
    }

    fn next_bits(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    #[test]
    fn float_and_double_formatting_match_java() {
        let Some((java, javac)) = java_and_javac() else {
            eprintln!("float formatting Java oracle skipped: no JDK found");
            return;
        };
        let dir =
            std::env::temp_dir().join(format!("arro-jls-float-format-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("FmtCheck.java");
        std::fs::write(
            &source,
            r#"import java.io.*;
public class FmtCheck {
  public static void main(String[] args) throws Exception {
    BufferedReader r = new BufferedReader(new InputStreamReader(System.in));
    StringBuilder out = new StringBuilder();
    String line;
    while ((line = r.readLine()) != null) {
      if (line.startsWith("d ")) {
        long bits = Long.parseUnsignedLong(line.substring(2), 16);
        double v = Double.longBitsToDouble(bits);
        out.append(Double.toString(v)).append('\t').append(Double.toHexString(v));
      } else {
        int bits = Integer.parseUnsignedInt(line.substring(2), 16);
        float v = Float.intBitsToFloat(bits);
        out.append(Float.toString(v)).append('\t').append(Float.toHexString(v));
      }
      out.append('\n');
    }
    System.out.print(out);
  }
}
"#,
        )
        .unwrap();
        let compile = Command::new(&javac)
            .arg("-d")
            .arg(&dir)
            .arg(&source)
            .output()
            .expect("javac runs");
        assert!(
            compile.status.success(),
            "javac failed: {}",
            String::from_utf8_lossy(&compile.stderr)
        );
        let mut doubles: Vec<u64> = vec![
            0x0000_0000_0000_0000,
            0x8000_0000_0000_0000,
            0x0000_0000_0000_0001,
            0x8000_0000_0000_0001,
            0x7ff0_0000_0000_0000,
            0xfff0_0000_0000_0000,
            0x7ff8_0000_0000_0000,
            0x7fefffff_ffffffff,
            0x0010_0000_0000_0000,
            0x3fd55555_55555555,
            0x400921fb_54442d18,
            0x412e8480_00000000,
            0x3eb0c6f7_a0b5ed8d,
            0x4341c379_37e08000,
        ];
        let mut floats: Vec<u32> = vec![
            0x0000_0000,
            0x8000_0000,
            0x0000_0001,
            0x8000_0001,
            0x7f80_0000,
            0xff80_0000,
            0x7fc0_0000,
            0x7f7f_ffff,
            0x0080_0000,
            0x3eaaaaab,
            0x40490fdb,
            0x4b189680,
            0x38d1b717,
            0x49ef6d72,
            0xca54a349,
            0xc8f04d44,
            0x49d723aa,
            0x4f000000,
            0x5f000000,
            0x1f800000,
        ];
        let mut state = 0x1234_5678_9abc_def1u64;
        while doubles.len() < 3000 {
            doubles.push(next_bits(&mut state));
        }
        while floats.len() < 3000 {
            floats.push(next_bits(&mut state) as u32);
        }
        let mut input = String::new();
        for bits in &doubles {
            input.push_str(&format!("d {bits:016x}\n"));
        }
        for bits in &floats {
            input.push_str(&format!("f {bits:08x}\n"));
        }
        let mut child = Command::new(&java)
            .arg("-cp")
            .arg(&dir)
            .arg("FmtCheck")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("java runs");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "java failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = expected.lines().collect();
        assert_eq!(lines.len(), doubles.len() + floats.len());
        let mut failures = Vec::new();
        for (index, bits) in doubles.iter().enumerate() {
            let (expected_dec, expected_hex) =
                lines[index].split_once('\t').unwrap_or((lines[index], ""));
            let value = f64::from_bits(*bits);
            let actual = format_java_double(value);
            if actual != expected_dec {
                failures.push(format!(
                    "double {bits:016x}: expected {:?}, got {:?}",
                    expected_dec, actual
                ));
            }
            let actual_hex = format_java_double_hex(value);
            if actual_hex != expected_hex {
                failures.push(format!(
                    "double hex {bits:016x}: expected {:?}, got {:?}",
                    expected_hex, actual_hex
                ));
            }
        }
        for (offset, bits) in floats.iter().enumerate() {
            let index = doubles.len() + offset;
            let (expected_dec, expected_hex) =
                lines[index].split_once('\t').unwrap_or((lines[index], ""));
            let value = f32::from_bits(*bits);
            let actual = format_java_float(value);
            if actual != expected_dec {
                failures.push(format!(
                    "float {bits:08x}: expected {:?}, got {:?}",
                    expected_dec, actual
                ));
            }
            let actual_hex = format_java_float_hex(value);
            if actual_hex != expected_hex {
                failures.push(format!(
                    "float hex {bits:08x}: expected {:?}, got {:?}",
                    expected_hex, actual_hex
                ));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            failures.is_empty(),
            "{} formatting mismatches, first ones:\n{}",
            failures.len(),
            failures.into_iter().take(10).collect::<Vec<_>>().join("\n")
        );
    }
}
