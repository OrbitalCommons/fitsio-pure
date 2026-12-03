//! The celestial projections of FITS WCS Paper II (Calabretta & Greisen
//! 2002), between native spherical coordinates `(φ, θ)` and projection-plane
//! coordinates `(x, y)`, all in degrees, as WCSLIB computes them.

use super::WcsError;

/// Degrees per radian.
pub(crate) const R2D: f64 = 180.0 / core::f64::consts::PI;

/// Slack for values a rounding error puts just outside their domain.
const TOLERANCE: f64 = 1e-13;

pub(crate) fn sind(a: f64) -> f64 {
    libm::sin(a / R2D)
}

pub(crate) fn cosd(a: f64) -> f64 {
    libm::cos(a / R2D)
}

/// `atan2(y, x)` in degrees.
pub(crate) fn atan2d(y: f64, x: f64) -> f64 {
    libm::atan2(y, x) * R2D
}

/// `asin` in degrees, of a value clamped to [-1, 1] when rounding has put it
/// just outside; an error further out.
fn asind(s: f64) -> Result<f64, WcsError> {
    if s.abs() > 1.0 + TOLERANCE {
        return Err(WcsError::OutOfDomain);
    }
    Ok(libm::asin(s.clamp(-1.0, 1.0)) * R2D)
}

/// A celestial projection and its parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Projection {
    /// `TAN`: gnomonic. Zenithal.
    Tan,
    /// `SIN`: orthographic, or slant orthographic with `PV2_1` = `xi` and
    /// `PV2_2` = `eta` (Paper II eq. 43-46). Zenithal.
    Sin {
        /// `PV2_1`, ξ.
        xi: f64,
        /// `PV2_2`, η.
        eta: f64,
    },
    /// `ARC`: zenithal equidistant.
    Arc,
    /// `ZEA`: zenithal equal-area.
    Zea,
    /// `STG`: stereographic. Zenithal.
    Stg,
    /// `CAR`: plate carrée. Cylindrical.
    Car,
    /// `MER`: Mercator. Cylindrical.
    Mer,
    /// `CEA`: cylindrical equal-area, with `PV2_1` = `lambda` (0 < λ ≤ 1).
    Cea {
        /// `PV2_1`, λ.
        lambda: f64,
    },
    /// `AIT`: Hammer-Aitoff. All-sky.
    Ait,
}

impl Projection {
    /// The projection for `code` (the three letters in `RA---TAN`), with
    /// `pv(m)` giving `PVi_m` of the latitude axis. Codes this module doesn't
    /// project, and parameters a projection doesn't take, are errors.
    pub(crate) fn new(
        code: &str,
        pv: impl Fn(usize) -> Option<f64>,
        max_m: Option<usize>,
    ) -> Result<Projection, WcsError> {
        let (projection, parameters) = match code {
            "TAN" => (Projection::Tan, 0),
            "SIN" => (
                Projection::Sin {
                    xi: pv(1).unwrap_or(0.0),
                    eta: pv(2).unwrap_or(0.0),
                },
                2,
            ),
            "ARC" => (Projection::Arc, 0),
            "ZEA" => (Projection::Zea, 0),
            "STG" => (Projection::Stg, 0),
            "CAR" => (Projection::Car, 0),
            "MER" => (Projection::Mer, 0),
            "CEA" => {
                let lambda = pv(1).unwrap_or(1.0);
                if !(lambda > 0.0 && lambda <= 1.0) {
                    return Err(WcsError::Invalid("CEA needs 0 < PV2_1 <= 1"));
                }
                (Projection::Cea { lambda }, 1)
            }
            "AIT" => (Projection::Ait, 0),
            _ => return Err(WcsError::Unsupported("a projection code this module lacks")),
        };
        if max_m.is_some_and(|m| m > parameters) {
            return Err(WcsError::Unsupported(
                "a PVi_m on the latitude axis that the projection doesn't take",
            ));
        }
        Ok(projection)
    }

    /// The native latitude of the reference point, θ₀: 90° for zenithal
    /// projections, 0 for the others. (The native longitude φ₀ is 0.)
    pub fn theta0(&self) -> f64 {
        match self {
            Projection::Tan
            | Projection::Sin { .. }
            | Projection::Arc
            | Projection::Zea
            | Projection::Stg => 90.0,
            Projection::Car | Projection::Mer | Projection::Cea { .. } | Projection::Ait => 0.0,
        }
    }

    /// Native `(φ, θ)` to projection-plane `(x, y)`, in degrees.
    pub(crate) fn forward(&self, phi: f64, theta: f64) -> Result<(f64, f64), WcsError> {
        let zenithal = |r: f64| (r * sind(phi), -r * cosd(phi));
        match *self {
            Projection::Tan => {
                let s = sind(theta);
                if s <= 0.0 {
                    return Err(WcsError::OutOfDomain);
                }
                Ok(zenithal(R2D * cosd(theta) / s))
            }
            Projection::Sin { xi, eta } => {
                // Beyond the horizon (Paper II eq. 46 for the slant form).
                let horizon = -atan2d(xi * sind(phi) - eta * cosd(phi), 1.0);
                if theta < horizon {
                    return Err(WcsError::OutOfDomain);
                }
                let z = 1.0 - sind(theta);
                let c = cosd(theta);
                Ok((
                    R2D * (c * sind(phi) + xi * z),
                    -R2D * (c * cosd(phi) - eta * z),
                ))
            }
            Projection::Arc => Ok(zenithal(90.0 - theta)),
            Projection::Zea => Ok(zenithal(2.0 * R2D * sind((90.0 - theta) / 2.0))),
            Projection::Stg => {
                let s = 1.0 + sind(theta);
                if s <= 0.0 {
                    return Err(WcsError::OutOfDomain);
                }
                Ok(zenithal(2.0 * R2D * cosd(theta) / s))
            }
            Projection::Car => Ok((phi, theta)),
            Projection::Mer => {
                if theta.abs() >= 90.0 {
                    return Err(WcsError::OutOfDomain);
                }
                Ok((phi, R2D * libm::log(libm::tan((90.0 + theta) / 2.0 / R2D))))
            }
            Projection::Cea { lambda } => Ok((phi, R2D * sind(theta) / lambda)),
            Projection::Ait => {
                let d = 1.0 + cosd(theta) * cosd(phi / 2.0);
                if d <= 0.0 {
                    return Err(WcsError::OutOfDomain);
                }
                let gamma = R2D * libm::sqrt(2.0 / d);
                Ok((
                    2.0 * gamma * cosd(theta) * sind(phi / 2.0),
                    gamma * sind(theta),
                ))
            }
        }
    }

    /// Projection-plane `(x, y)` to native `(φ, θ)`, in degrees.
    /// Projection-plane `(x, y)` to native `(φ, θ)`, in degrees. As
    /// WCSLIB's bounds check, a point whose φ is beyond ±180° (a cylindrical
    /// projection's plane continues past it) is outside the domain.
    pub(crate) fn inverse(&self, x: f64, y: f64) -> Result<(f64, f64), WcsError> {
        let (phi, theta) = self.unbounded_inverse(x, y)?;
        if phi.abs() > 180.0 + TOLERANCE || theta.abs() > 90.0 + TOLERANCE {
            return Err(WcsError::OutOfDomain);
        }
        Ok((phi.clamp(-180.0, 180.0), theta.clamp(-90.0, 90.0)))
    }

    fn unbounded_inverse(&self, x: f64, y: f64) -> Result<(f64, f64), WcsError> {
        // φ of a zenithal projection; 0 at the reference point.
        let phi = |x: f64, y: f64| {
            if x == 0.0 && y == 0.0 {
                0.0
            } else {
                atan2d(x, -y)
            }
        };
        let r = libm::hypot(x, y);
        match *self {
            Projection::Tan => Ok((phi(x, y), atan2d(R2D, r))),
            Projection::Sin { xi, eta } => {
                // With z = 1 - sin θ, (X - ξz)² + (Y - ηz)² = cos² θ = z(2 - z):
                // a z² - 2 b z + c = 0. The root nearer the reference point
                // (smaller z), written to keep its precision when z is small.
                let (xx, yy) = (x / R2D, y / R2D);
                let a = 1.0 + xi * xi + eta * eta;
                let b = 1.0 + xi * xx + eta * yy;
                let c = xx * xx + yy * yy;
                let d = b * b - a * c;
                if d < -TOLERANCE {
                    return Err(WcsError::OutOfDomain);
                }
                let root = libm::sqrt(d.max(0.0));
                let mut z = if b + root == 0.0 { 0.0 } else { c / (b + root) };
                if z < -TOLERANCE {
                    z = (b + root) / a;
                }
                let z = z.max(0.0);
                if z > 2.0 + TOLERANCE {
                    return Err(WcsError::OutOfDomain);
                }
                let z = z.min(2.0);
                let theta = atan2d(1.0 - z, libm::sqrt(z * (2.0 - z)));
                Ok((phi(xx - xi * z, yy - eta * z), theta))
            }
            Projection::Arc => {
                if r > 180.0 + TOLERANCE {
                    return Err(WcsError::OutOfDomain);
                }
                Ok((phi(x, y), 90.0 - r.min(180.0)))
            }
            Projection::Zea => {
                let w = r / (2.0 * R2D);
                Ok((phi(x, y), 90.0 - 2.0 * asind(w)?))
            }
            Projection::Stg => Ok((phi(x, y), 90.0 - 2.0 * atan2d(r, 2.0 * R2D))),
            Projection::Car => {
                if y.abs() > 90.0 + TOLERANCE {
                    return Err(WcsError::OutOfDomain);
                }
                Ok((x, y.clamp(-90.0, 90.0)))
            }
            Projection::Mer => Ok((x, 2.0 * atan2d(libm::exp(y / R2D), 1.0) - 90.0)),
            Projection::Cea { lambda } => Ok((x, asind(lambda * y / R2D)?)),
            Projection::Ait => {
                let u = x / (4.0 * R2D);
                let v = y / (2.0 * R2D);
                let mut z2 = 1.0 - u * u - v * v;
                if z2 < 0.5 {
                    if z2 < 0.5 - TOLERANCE {
                        return Err(WcsError::OutOfDomain);
                    }
                    z2 = 0.5;
                }
                let z = libm::sqrt(z2);
                let phi = 2.0 * atan2d(2.0 * u * z, 2.0 * z2 - 1.0);
                Ok((phi, asind(2.0 * v * z)?))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Projection; 9] = [
        Projection::Tan,
        Projection::Sin {
            xi: 0.13,
            eta: -0.08,
        },
        Projection::Arc,
        Projection::Zea,
        Projection::Stg,
        Projection::Car,
        Projection::Mer,
        Projection::Cea { lambda: 0.7 },
        Projection::Ait,
    ];

    /// Every projection inverts itself over its domain.
    #[test]
    fn projections_round_trip() {
        for projection in ALL {
            for i in 0..36 {
                for j in 0..17 {
                    let phi = -175.0 + 10.0 * i as f64;
                    // Above the slant SIN's horizon, which reaches
                    // atan(hypot(ξ, η)) = 8.7°.
                    let theta = if projection.theta0() == 90.0 {
                        9.0 + 4.75 * j as f64
                    } else {
                        -80.0 + 10.0 * j as f64
                    };
                    let (x, y) = projection
                        .forward(phi, theta)
                        .unwrap_or_else(|e| panic!("{projection:?} ({phi}, {theta}): {e}"));
                    let (p, t) = projection.inverse(x, y).unwrap();
                    assert!(
                        (p - phi).abs() < 1e-9 && (t - theta).abs() < 1e-9,
                        "{projection:?} ({phi}, {theta}) -> ({x}, {y}) -> ({p}, {t})"
                    );
                }
            }
        }
    }

    /// Points outside each projection's domain are errors.
    #[test]
    fn outside_the_domain_is_an_error() {
        assert!(Projection::Tan.forward(10.0, -1.0).is_err());
        let sin = Projection::Sin { xi: 0.0, eta: 0.0 };
        assert!(sin.forward(10.0, -1.0).is_err());
        assert!(sin.inverse(60.0, 0.0).is_err());
        assert!(Projection::Zea.inverse(120.0, 0.0).is_err());
        assert!(Projection::Car.inverse(0.0, 91.0).is_err());
        assert!(Projection::Ait.inverse(170.0, 60.0).is_err());
        assert!(Projection::Mer.forward(0.0, 90.0).is_err());
        assert!(Projection::Cea { lambda: 1.0 }.inverse(0.0, 58.0).is_err());
        assert!(Projection::Stg.forward(0.0, -90.0).is_err());
    }

    /// Projection parameters a projection doesn't take, and projection
    /// codes this module lacks, are errors.
    #[test]
    fn unknown_projections_and_parameters_are_errors() {
        let none = |_| None;
        for code in [
            "ZPN", "AZP", "TPV", "HPX", "COE", "BON", "MOL", "SFL", "PAR",
        ] {
            assert!(Projection::new(code, none, None).is_err(), "{code}");
        }
        assert!(Projection::new("TAN", |_| Some(0.1), Some(1)).is_err());
        assert!(Projection::new("CEA", |_| Some(1.5), Some(1)).is_err());
        assert!(Projection::new("SIN", |_| Some(0.1), Some(3)).is_err());
        assert_eq!(
            Projection::new("SIN", |m| [0.0, 0.2, 0.3][m].into(), Some(2)).unwrap(),
            Projection::Sin { xi: 0.2, eta: 0.3 }
        );
    }
}
