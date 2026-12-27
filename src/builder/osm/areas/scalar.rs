use std::{
    borrow::Borrow,
    cmp::Ordering,
    ops::{Add, Div, Mul, Sub},
};

use num_rational::{BigRational, Ratio};
use num_traits::{CheckedAdd, CheckedMul, CheckedSub, ToPrimitive};

type Word = Ratio<i128>;

#[derive(Debug, Clone)]
pub(super) enum Scalar {
    Word(Word),
    Big(Box<BigRational>),
}

impl Scalar {
    fn from_word(word: Word) -> Option<Self> {
        #[cfg(test)]
        if super::reference::active() {
            return None;
        }
        (*word.numer() != i128::MIN).then_some(Self::Word(word))
    }

    pub(super) fn big(&self) -> BigRational {
        match self {
            Self::Word(word) => {
                BigRational::new_raw((*word.numer()).into(), (*word.denom()).into())
            }
            Self::Big(big) => big.as_ref().clone(),
        }
    }

    fn combine(
        &self,
        other: &Self,
        word: impl Fn(&Word, &Word) -> Option<Word>,
        big: impl Fn(BigRational, BigRational) -> BigRational,
    ) -> Self {
        if let (Self::Word(a), Self::Word(b)) = (self, other)
            && let Some(result) = word(a, b).and_then(Self::from_word)
        {
            return result;
        }
        big(self.big(), other.big()).into()
    }

    fn reciprocal(&self) -> Self {
        match self {
            Self::Word(word) => Self::Word(word.recip()),
            Self::Big(big) => big.recip().into(),
        }
    }

    pub(super) fn to_f64(&self) -> Option<f64> {
        match self {
            Self::Word(word) => Some(*word.numer() as f64 / *word.denom() as f64),
            Self::Big(big) => big.to_f64(),
        }
    }

    pub(super) fn to_i32(&self) -> Option<i32> {
        match self {
            Self::Word(word) => word.to_integer().to_i32(),
            Self::Big(big) => big.to_i32(),
        }
    }

    pub(super) fn is_integer(&self) -> bool {
        match self {
            Self::Word(word) => word.is_integer(),
            Self::Big(big) => big.is_integer(),
        }
    }

    pub(super) fn ceil(&self) -> Self {
        self.big().ceil().into()
    }
}

impl From<i128> for Scalar {
    fn from(value: i128) -> Self {
        Self::from_word(Word::from_integer(value))
            .unwrap_or_else(|| BigRational::from_integer(value.into()).into())
    }
}

impl From<BigRational> for Scalar {
    fn from(value: BigRational) -> Self {
        value
            .numer()
            .to_i128()
            .zip(value.denom().to_i128())
            .and_then(|(numerator, denominator)| {
                Self::from_word(Word::new_raw(numerator, denominator))
            })
            .unwrap_or_else(|| Self::Big(Box::new(value)))
    }
}

macro_rules! operator {
    ($operator:ident, $method:ident, $combine:expr) => {
        impl<T: Borrow<Scalar>> $operator<T> for &Scalar {
            type Output = Scalar;

            fn $method(self, other: T) -> Scalar {
                $combine(self, other.borrow())
            }
        }

        impl<T: Borrow<Scalar>> $operator<T> for Scalar {
            type Output = Scalar;

            fn $method(self, other: T) -> Scalar {
                $combine(&self, other.borrow())
            }
        }
    };
}

operator!(Add, add, |a: &Scalar, b| a.combine(
    b,
    Word::checked_add,
    BigRational::add
));
operator!(Sub, sub, |a: &Scalar, b| a.combine(
    b,
    Word::checked_sub,
    BigRational::sub
));
operator!(Mul, mul, |a: &Scalar, b| a.combine(
    b,
    Word::checked_mul,
    BigRational::mul
));
operator!(Div, div, |a: &Scalar, b: &Scalar| a * b.reciprocal());

impl Ord for Scalar {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Word(a), Self::Word(b)) => a.cmp(b),
            _ => self.big().cmp(&other.big()),
        }
    }
}

impl PartialOrd for Scalar {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Scalar {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Scalar {}
