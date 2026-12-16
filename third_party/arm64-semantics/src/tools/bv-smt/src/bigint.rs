// Copyright 2026 Google LLC
//
// All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
// limitations under the License.

//! Exact arbitrary-precision signed integers (`BigInt`) and reduced rationals (`BigRat`).
//!
//! Zero external dependencies so `tools/Cargo.lock` stays minimal and offline-clean.
//! Handles arbitrary-width `BitVec` values (64/128/256+ bits) and exact Simplex pivots /
//! Farkas certificates with zero overflow.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cmp::Ordering;
use std::fmt;
use std::ops::{Add, Div, Mul, Neg, Rem, Sub};

/// Arbitrary-precision signed integer stored as sign + little-endian base-`2^32` limbs.
/// Zero is canonically `neg = false, limbs = []`.
#[derive(Clone, Eq, PartialEq, Hash, Default)]
pub struct BigInt {
    neg: bool,
    limbs: Vec<u32>,
}

impl BigInt {
    pub fn zero() -> Self {
        Self { neg: false, limbs: Vec::new() }
    }

    pub fn one() -> Self {
        Self { neg: false, limbs: vec![1] }
    }

    pub fn from_u64(v: u64) -> Self {
        if v == 0 {
            Self::zero()
        } else if v <= u32::MAX as u64 {
            Self { neg: false, limbs: vec![v as u32] }
        } else {
            Self { neg: false, limbs: vec![v as u32, (v >> 32) as u32] }
        }
    }

    pub fn from_u128(v: u128) -> Self {
        let mut x = v;
        let mut limbs = Vec::new();
        while x != 0 {
            limbs.push(x as u32);
            x >>= 32;
        }
        Self { neg: false, limbs }
    }

    pub fn from_i64(v: i64) -> Self {
        if v == 0 {
            Self::zero()
        } else if v > 0 {
            Self::from_u64(v as u64)
        } else {
            let mut r = Self::from_u64(v.unsigned_abs());
            r.neg = true;
            r
        }
    }

    pub fn from_i128(v: i128) -> Self {
        if v == 0 {
            Self::zero()
        } else if v > 0 {
            Self::from_u128(v as u128)
        } else {
            let mut r = Self::from_u128(v.unsigned_abs());
            r.neg = true;
            r
        }
    }

    pub fn pow2(exp: u32) -> Self {
        let word = (exp / 32) as usize;
        let bit = exp % 32;
        let mut limbs = vec![0u32; word + 1];
        limbs[word] = 1u32 << bit;
        Self { neg: false, limbs }
    }

    pub fn mask(width: u32) -> Self {
        if width == 0 {
            return Self::zero();
        }
        let full = (width / 32) as usize;
        let rem = width % 32;
        let mut limbs = vec![u32::MAX; full];
        if rem > 0 {
            limbs.push((1u32 << rem) - 1);
        }
        let mut r = Self { neg: false, limbs };
        r.normalize();
        r
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
        if self.limbs.is_empty() {
            self.neg = false;
        }
    }

    pub fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    pub fn is_neg(&self) -> bool {
        self.neg && !self.limbs.is_empty()
    }

    pub fn is_pos(&self) -> bool {
        !self.neg && !self.limbs.is_empty()
    }

    pub fn signum(&self) -> i8 {
        if self.limbs.is_empty() {
            0
        } else if self.neg {
            -1
        } else {
            1
        }
    }

    pub fn abs(&self) -> Self {
        Self { neg: false, limbs: self.limbs.clone() }
    }

    pub fn to_u64(&self) -> Option<u64> {
        if self.neg || self.limbs.len() > 2 {
            return None;
        }
        let lo = *self.limbs.first().unwrap_or(&0) as u64;
        let hi = *self.limbs.get(1).unwrap_or(&0) as u64;
        Some(lo | (hi << 32))
    }

    pub fn to_i64(&self) -> Option<i64> {
        let u = self.abs().to_u64()?;
        if !self.neg {
            i64::try_from(u).ok()
        } else if u == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else if u <= i64::MAX as u64 {
            Some(-(u as i64))
        } else {
            None
        }
    }

    pub fn bit_len(&self) -> u32 {
        match self.limbs.last() {
            None => 0,
            Some(&top) => ((self.limbs.len() - 1) as u32) * 32 + (32 - top.leading_zeros()),
        }
    }

    pub fn test_bit(&self, idx: u32) -> bool {
        debug_assert!(!self.neg, "test_bit expects non-negative BigInt");
        let w = (idx / 32) as usize;
        let b = idx % 32;
        self.limbs.get(w).is_some_and(|&limb| ((limb >> b) & 1) != 0)
    }

    pub fn set_bit(&mut self, idx: u32) {
        debug_assert!(!self.neg);
        let w = (idx / 32) as usize;
        let b = idx % 32;
        if self.limbs.len() <= w {
            self.limbs.resize(w + 1, 0);
        }
        self.limbs[w] |= 1u32 << b;
    }

    pub fn bitand(&self, rhs: &Self) -> Self {
        debug_assert!(!self.neg && !rhs.neg);
        let n = self.limbs.len().min(rhs.limbs.len());
        let mut limbs = Vec::with_capacity(n);
        for i in 0..n {
            limbs.push(self.limbs[i] & rhs.limbs[i]);
        }
        let mut r = Self { neg: false, limbs };
        r.normalize();
        r
    }

    pub fn bitor(&self, rhs: &Self) -> Self {
        debug_assert!(!self.neg && !rhs.neg);
        let n = self.limbs.len().max(rhs.limbs.len());
        let mut limbs = Vec::with_capacity(n);
        for i in 0..n {
            let a = *self.limbs.get(i).unwrap_or(&0);
            let b = *rhs.limbs.get(i).unwrap_or(&0);
            limbs.push(a | b);
        }
        let mut r = Self { neg: false, limbs };
        r.normalize();
        r
    }

    pub fn bitxor(&self, rhs: &Self) -> Self {
        debug_assert!(!self.neg && !rhs.neg);
        let n = self.limbs.len().max(rhs.limbs.len());
        let mut limbs = Vec::with_capacity(n);
        for i in 0..n {
            let a = *self.limbs.get(i).unwrap_or(&0);
            let b = *rhs.limbs.get(i).unwrap_or(&0);
            limbs.push(a ^ b);
        }
        let mut r = Self { neg: false, limbs };
        r.normalize();
        r
    }

    pub fn shl(&self, bits: u32) -> Self {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let word_shift = (bits / 32) as usize;
        let bit_shift = bits % 32;
        let mut limbs = vec![0u32; word_shift];
        let mut carry = 0u32;
        for &l in &self.limbs {
            if bit_shift == 0 {
                limbs.push(l);
            } else {
                limbs.push((l << bit_shift) | carry);
                carry = l >> (32 - bit_shift);
            }
        }
        if carry != 0 {
            limbs.push(carry);
        }
        let mut r = Self { neg: self.neg, limbs };
        r.normalize();
        r
    }

    pub fn shr(&self, bits: u32) -> Self {
        debug_assert!(!self.neg);
        let word_shift = (bits / 32) as usize;
        if word_shift >= self.limbs.len() {
            return Self::zero();
        }
        let bit_shift = bits % 32;
        let mut limbs = Vec::with_capacity(self.limbs.len() - word_shift);
        for i in word_shift..self.limbs.len() {
            let cur = self.limbs[i];
            if bit_shift == 0 {
                limbs.push(cur);
            } else {
                let next = *self.limbs.get(i + 1).unwrap_or(&0);
                limbs.push((cur >> bit_shift) | (next << (32 - bit_shift)));
            }
        }
        let mut r = Self { neg: false, limbs };
        r.normalize();
        r
    }

    /// Reduce `self` modulo `2^w` into `[0, 2^w)`.
    pub fn mod_pow2(&self, w: u32) -> Self {
        if w == 0 {
            return Self::zero();
        }
        let m = Self::mask(w);
        if !self.neg {
            self.bitand(&m)
        } else {
            let r = self.abs().bitand(&m);
            if r.is_zero() {
                Self::zero()
            } else {
                &Self::pow2(w) - &r
            }
        }
    }

    /// Signed two's-complement interpretation of a `w`-bit unsigned value.
    pub fn to_signed(&self, w: u32) -> Self {
        if w == 0 {
            return Self::zero();
        }
        let u = self.mod_pow2(w);
        if u.test_bit(w - 1) {
            &u - &Self::pow2(w)
        } else {
            u
        }
    }

    fn cmp_mag(a: &[u32], b: &[u32]) -> Ordering {
        if a.len() != b.len() {
            return a.len().cmp(&b.len());
        }
        for i in (0..a.len()).rev() {
            if a[i] != b[i] {
                return a[i].cmp(&b[i]);
            }
        }
        Ordering::Equal
    }

    fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
        let n = a.len().max(b.len());
        let mut out = Vec::with_capacity(n + 1);
        let mut carry = 0u64;
        for i in 0..n {
            let av = *a.get(i).unwrap_or(&0) as u64;
            let bv = *b.get(i).unwrap_or(&0) as u64;
            let sum = av + bv + carry;
            out.push(sum as u32);
            carry = sum >> 32;
        }
        if carry != 0 {
            out.push(carry as u32);
        }
        out
    }

    /// Requires `cmp_mag(a, b) >= Equal`.
    fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
        let mut out = Vec::with_capacity(a.len());
        let mut borrow = 0i64;
        for i in 0..a.len() {
            let av = a[i] as i64;
            let bv = *b.get(i).unwrap_or(&0) as i64;
            let mut diff = av - bv - borrow;
            if diff < 0 {
                diff += 1i64 << 32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            out.push(diff as u32);
        }
        out
    }

    fn mul_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
        if a.is_empty() || b.is_empty() {
            return Vec::new();
        }
        let mut out = vec![0u32; a.len() + b.len()];
        for i in 0..a.len() {
            let mut carry = 0u64;
            let av = a[i] as u64;
            for j in 0..b.len() {
                let prod = av * (b[j] as u64) + (out[i + j] as u64) + carry;
                out[i + j] = prod as u32;
                carry = prod >> 32;
            }
            out[i + b.len()] = carry as u32;
        }
        out
    }

    /// Unsigned quotient and remainder (`|self| / |rhs|`, `|self| % |rhs|`).
    pub fn div_rem_unsigned(a: &Self, b: &Self) -> (Self, Self) {
        assert!(!b.is_zero(), "BigInt division by zero");
        let aa = a.abs();
        let bb = b.abs();
        if aa < bb {
            return (Self::zero(), aa);
        }
        if bb.limbs.len() == 1 {
            let d = bb.limbs[0] as u64;
            let mut q = vec![0u32; aa.limbs.len()];
            let mut rem = 0u64;
            for i in (0..aa.limbs.len()).rev() {
                let cur = (rem << 32) | (aa.limbs[i] as u64);
                q[i] = (cur / d) as u32;
                rem = cur % d;
            }
            let mut qbi = Self { neg: false, limbs: q };
            qbi.normalize();
            return (qbi, Self::from_u64(rem));
        }
        // Binary long division (exact, simple, fast for <= 512-bit operands).
        let nbits = aa.bit_len();
        let mut q = Self::zero();
        let mut r = Self::zero();
        for bit in (0..nbits).rev() {
            r = r.shl(1);
            if aa.test_bit(bit) {
                r.set_bit(0);
            }
            if r >= bb {
                r = &r - &bb;
                q.set_bit(bit);
            }
        }
        q.normalize();
        r.normalize();
        (q, r)
    }

    /// SMT-LIB2 / Lean Euclidean division and remainder (`0 <= r < |b|`, `a = b * q + r`).
    pub fn div_rem_euclid(&self, rhs: &Self) -> (Self, Self) {
        assert!(!rhs.is_zero(), "Euclidean division by zero");
        let (q_u, r_u) = Self::div_rem_unsigned(self, rhs);
        if !self.neg {
            let q = if rhs.neg { -q_u } else { q_u };
            (q, r_u)
        } else if r_u.is_zero() {
            let q = if rhs.neg { q_u } else { -q_u };
            (q, Self::zero())
        } else {
            let abs_b = rhs.abs();
            let q_mag = &q_u + &Self::one();
            let q = if rhs.neg { q_mag } else { -q_mag };
            let r = &abs_b - &r_u;
            (q, r)
        }
    }

    pub fn gcd(&self, other: &Self) -> Self {
        let mut a = self.abs();
        let mut b = other.abs();
        while !b.is_zero() {
            let (_, r) = Self::div_rem_unsigned(&a, &b);
            a = b;
            b = r;
        }
        a
    }

    pub fn lcm(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let g = self.gcd(other);
        let (q, _) = Self::div_rem_unsigned(&self.abs(), &g);
        &q * &other.abs()
    }

    pub fn parse_dec(s: &str) -> Option<Self> {
        let s = s.trim();
        let (neg, digits) = if let Some(rest) = s.strip_prefix('-') {
            (true, rest)
        } else {
            (false, s)
        };
        if digits.is_empty() {
            return None;
        }
        let mut acc = Self::zero();
        let ten = Self::from_u64(10);
        for ch in digits.chars() {
            let d = ch.to_digit(10)?;
            acc = &(&acc * &ten) + &Self::from_u64(d as u64);
        }
        if neg && !acc.is_zero() {
            acc.neg = true;
        }
        Some(acc)
    }

    pub fn parse_hex(s: &str) -> Option<Self> {
        if s.is_empty() {
            return None;
        }
        let mut acc = Self::zero();
        for ch in s.chars() {
            let d = ch.to_digit(16)?;
            acc = acc.shl(4).bitor(&Self::from_u64(d as u64));
        }
        Some(acc)
    }

    pub fn parse_bin(s: &str) -> Option<Self> {
        if s.is_empty() {
            return None;
        }
        let mut acc = Self::zero();
        for ch in s.chars() {
            let d = match ch {
                '0' => 0u64,
                '1' => 1u64,
                _ => return None,
            };
            acc = acc.shl(1).bitor(&Self::from_u64(d));
        }
        Some(acc)
    }

    pub fn is_pow2(&self) -> Option<u32> {
        if !self.is_pos() {
            return None;
        }
        let bit = self.bit_len() - 1;
        if *self == Self::pow2(bit) {
            Some(bit)
        } else {
            None
        }
    }
}

impl Ord for BigInt {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.neg, other.neg) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => Self::cmp_mag(&self.limbs, &other.limbs),
            (true, true) => Self::cmp_mag(&other.limbs, &self.limbs),
        }
    }
}

impl PartialOrd for BigInt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Neg for &BigInt {
    type Output = BigInt;
    fn neg(self) -> BigInt {
        if self.is_zero() {
            BigInt::zero()
        } else {
            BigInt { neg: !self.neg, limbs: self.limbs.clone() }
        }
    }
}

impl Neg for BigInt {
    type Output = BigInt;
    fn neg(mut self) -> BigInt {
        if !self.is_zero() {
            self.neg = !self.neg;
        }
        self
    }
}

impl Add for &BigInt {
    type Output = BigInt;
    fn add(self, rhs: &BigInt) -> BigInt {
        if self.neg == rhs.neg {
            let mut r = BigInt { neg: self.neg, limbs: BigInt::add_mag(&self.limbs, &rhs.limbs) };
            r.normalize();
            r
        } else {
            match BigInt::cmp_mag(&self.limbs, &rhs.limbs) {
                Ordering::Equal => BigInt::zero(),
                Ordering::Greater => {
                    let mut r = BigInt {
                        neg: self.neg,
                        limbs: BigInt::sub_mag(&self.limbs, &rhs.limbs),
                    };
                    r.normalize();
                    r
                }
                Ordering::Less => {
                    let mut r = BigInt {
                        neg: rhs.neg,
                        limbs: BigInt::sub_mag(&rhs.limbs, &self.limbs),
                    };
                    r.normalize();
                    r
                }
            }
        }
    }
}

impl Sub for &BigInt {
    type Output = BigInt;
    fn sub(self, rhs: &BigInt) -> BigInt {
        self + &(-rhs)
    }
}

impl Mul for &BigInt {
    type Output = BigInt;
    fn mul(self, rhs: &BigInt) -> BigInt {
        if self.is_zero() || rhs.is_zero() {
            return BigInt::zero();
        }
        let mut r = BigInt {
            neg: self.neg != rhs.neg,
            limbs: BigInt::mul_mag(&self.limbs, &rhs.limbs),
        };
        r.normalize();
        r
    }
}

impl Div for &BigInt {
    type Output = BigInt;
    fn div(self, rhs: &BigInt) -> BigInt {
        self.div_rem_euclid(rhs).0
    }
}

impl Rem for &BigInt {
    type Output = BigInt;
    fn rem(self, rhs: &BigInt) -> BigInt {
        self.div_rem_euclid(rhs).1
    }
}

impl fmt::Display for BigInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_zero() {
            return write!(f, "0");
        }
        if self.neg {
            write!(f, "-")?;
        }
        let base = BigInt::from_u64(1_000_000_000);
        let mut cur = self.abs();
        let mut chunks = Vec::new();
        while !cur.is_zero() {
            let (q, r) = BigInt::div_rem_unsigned(&cur, &base);
            chunks.push(r.to_u64().unwrap() as u32);
            cur = q;
        }
        if let Some(&top) = chunks.last() {
            write!(f, "{top}")?;
            for &c in chunks[..chunks.len() - 1].iter().rev() {
                write!(f, "{c:09}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Debug for BigInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for BigInt {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for BigInt {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        BigInt::parse_dec(&s).ok_or_else(|| serde::de::Error::custom(format!("invalid BigInt: {s}")))
    }
}

/// Exact reduced rational number `num / den` with `den > 0` and `gcd(|num|, den) = 1`.
#[derive(Clone, Eq, PartialEq, Hash)]
pub struct BigRat {
    pub num: BigInt,
    pub den: BigInt,
}

impl BigRat {
    pub fn zero() -> Self {
        Self { num: BigInt::zero(), den: BigInt::one() }
    }

    pub fn one() -> Self {
        Self { num: BigInt::one(), den: BigInt::one() }
    }

    pub fn from_int(n: BigInt) -> Self {
        Self { num: n, den: BigInt::one() }
    }

    pub fn from_i64(n: i64) -> Self {
        Self::from_int(BigInt::from_i64(n))
    }

    pub fn new(mut num: BigInt, mut den: BigInt) -> Self {
        assert!(!den.is_zero(), "BigRat zero denominator");
        if num.is_zero() {
            return Self::zero();
        }
        if den.is_neg() {
            num = -num;
            den = -den;
        }
        let g = num.gcd(&den);
        if g > BigInt::one() {
            let (qn, _) = BigInt::div_rem_unsigned(&num, &g);
            let (qd, _) = BigInt::div_rem_unsigned(&den, &g);
            num = if num.is_neg() { -qn } else { qn };
            den = qd;
        }
        Self { num, den }
    }

    pub fn is_zero(&self) -> bool {
        self.num.is_zero()
    }

    pub fn is_pos(&self) -> bool {
        self.num.is_pos()
    }

    pub fn is_neg(&self) -> bool {
        self.num.is_neg()
    }

    pub fn is_int(&self) -> bool {
        self.den == BigInt::one()
    }

    pub fn floor(&self) -> BigInt {
        self.num.div_rem_euclid(&self.den).0
    }

    pub fn recip(&self) -> Self {
        assert!(!self.is_zero(), "BigRat reciprocal of zero");
        Self::new(self.den.clone(), self.num.clone())
    }
}

impl Ord for BigRat {
    fn cmp(&self, other: &Self) -> Ordering {
        (&self.num * &other.den).cmp(&(&other.num * &self.den))
    }
}

impl PartialOrd for BigRat {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Neg for &BigRat {
    type Output = BigRat;
    fn neg(self) -> BigRat {
        BigRat { num: -&self.num, den: self.den.clone() }
    }
}

impl Add for &BigRat {
    type Output = BigRat;
    fn add(self, rhs: &BigRat) -> BigRat {
        if self.is_zero() {
            return rhs.clone();
        }
        if rhs.is_zero() {
            return self.clone();
        }
        BigRat::new(&(&self.num * &rhs.den) + &(&rhs.num * &self.den), &self.den * &rhs.den)
    }
}

impl Sub for &BigRat {
    type Output = BigRat;
    fn sub(self, rhs: &BigRat) -> BigRat {
        self + &(-rhs)
    }
}

impl Mul for &BigRat {
    type Output = BigRat;
    fn mul(self, rhs: &BigRat) -> BigRat {
        if self.is_zero() || rhs.is_zero() {
            return BigRat::zero();
        }
        BigRat::new(&self.num * &rhs.num, &self.den * &rhs.den)
    }
}

impl Div for &BigRat {
    type Output = BigRat;
    fn div(self, rhs: &BigRat) -> BigRat {
        self * &rhs.recip()
    }
}

impl fmt::Display for BigRat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_int() {
            write!(f, "{}", self.num)
        } else {
            write!(f, "{}/{}", self.num, self.den)
        }
    }
}

impl fmt::Debug for BigRat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
