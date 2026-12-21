//! Sine and cosine rounded from double-double precision. PostgreSQL's reference build gets these
//! from a libm that rounds (in practice) correctly; host and musl libms differ from it by an ulp,
//! which shows in `circle`-to-`polygon` vertices.

/// An unevaluated sum `hi + lo` with `|lo|` far below `|hi|`.
#[derive(Clone, Copy)]
struct Wide {
    hi: f64,
    lo: f64,
}

impl Wide {
    fn normalized(hi: f64, lo: f64) -> Wide {
        let sum = hi + lo;
        Wide { hi: sum, lo: lo - (sum - hi) }
    }

    fn add(self, other: Wide) -> Wide {
        let sum = self.hi + other.hi;
        let shifted = sum - self.hi;
        let error = (self.hi - (sum - shifted)) + (other.hi - shifted);
        Wide::normalized(sum, error + self.lo + other.lo)
    }

    fn mul(self, other: Wide) -> Wide {
        let product = self.hi * other.hi;
        let error = self.hi.mul_add(other.hi, -product);
        Wide::normalized(product, error + self.hi * other.lo + self.lo * other.hi)
    }

    fn div(self, divisor: f64) -> Wide {
        let quotient = self.hi / divisor;
        let remainder = (-quotient).mul_add(divisor, self.hi) + self.lo;
        Wide::normalized(quotient, remainder / divisor)
    }
}

/// Taylor series from `term` of degree `degree`, for `|x| <= pi/4`.
fn series(x_squared: Wide, mut term: Wide, mut degree: u32) -> f64 {
    let mut sum = term;
    while degree < 30 {
        term = term.mul(x_squared).div(-f64::from((degree + 1) * (degree + 2)));
        sum = sum.add(term);
        degree += 2;
    }
    sum.hi
}

/// `(sin, cos)` of an angle in `[0, 2*pi]`.
pub fn sin_cos(angle: f64) -> (f64, f64) {
    use std::f64::consts::FRAC_PI_2;
    /// `pi/2 - FRAC_PI_2`.
    const FRAC_PI_2_TAIL: f64 = 6.123_233_995_736_766e-17;
    let quadrant = (angle / FRAC_PI_2).round();
    let pi = Wide { hi: FRAC_PI_2, lo: FRAC_PI_2_TAIL };
    let reduced = Wide { hi: angle, lo: 0.0 }.add(pi.mul(Wide { hi: -quadrant, lo: 0.0 }));
    let squared = reduced.mul(reduced);
    let sin = series(squared, reduced, 1);
    let cos = series(squared, Wide { hi: 1.0, lo: 0.0 }, 0);
    match (quadrant as i64).rem_euclid(4) {
        0 => (sin, cos),
        1 => (cos, -sin),
        2 => (-sin, -cos),
        _ => (-cos, sin),
    }
}

#[cfg(test)]
mod tests {
    use super::sin_cos;

    /// The twelve vertex angles of `polygon(circle)`, as PostgreSQL 18.6 prints `sin` and `cos`.
    #[test]
    fn matches_the_reference_libm() {
        let step = 2.0 * std::f64::consts::PI / 12.0;
        let expected: [(f64, f64); 12] = [
            (0.0, 1.0),
            (0.49999999999999994, 0.8660254037844387),
            (0.8660254037844386, 0.5000000000000001),
            (1.0, 6.123233995736766e-17),
            (0.8660254037844387, -0.4999999999999998),
            (0.5000000000000003, -0.8660254037844385),
            (1.2246467991473532e-16, -1.0),
            (-0.4999999999999997, -0.8660254037844388),
            (-0.8660254037844384, -0.5000000000000004),
            (-1.0, -1.8369701987210297e-16),
            (-0.866025403784439, 0.49999999999999933),
            (-0.5000000000000004, 0.8660254037844384),
        ];
        for (i, want) in expected.into_iter().enumerate() {
            assert_eq!(sin_cos(i as f64 * step), want, "vertex {i}");
        }
    }
}
