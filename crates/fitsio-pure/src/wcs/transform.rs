//! Pixel ↔ world transformations of a [`WcsKeys`]: the linear part, SIP
//! distortion, a celestial projection and its spherical rotation (FITS WCS
//! Papers I and II, as WCSLIB computes them), and linear and spectral axes.

use alloc::vec;
use alloc::vec::Vec;

use super::projection::{atan2d, cosd, sind, Projection};
use super::{axis_type, is_latitude, is_longitude, projection_code, SipPolynomial, WcsKeys};

/// Slack for values a rounding error puts just outside their domain.
const TOLERANCE: f64 = 1e-10;

/// Why a WCS or a point can't be transformed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WcsError {
    /// The WCS uses something this module doesn't compute: a projection,
    /// projection parameter, spectral algorithm, unit or distortion. It is
    /// refused rather than computed wrongly.
    Unsupported(&'static str),
    /// The WCS keywords are inconsistent: a singular linear part, a
    /// celestial pole the reference point can't have, or an out-of-range
    /// projection parameter.
    Invalid(&'static str),
    /// The coordinates given don't have one value per WCS axis.
    Axes {
        /// The number of WCS axes.
        expected: usize,
        /// The number of coordinates given.
        got: usize,
    },
    /// The point is outside the projection's domain: beyond a zenithal
    /// projection's horizon, off an all-sky projection's boundary, or
    /// beyond a cylindrical projection's poles.
    OutOfDomain,
    /// Inverting SIP distortion by iteration didn't converge.
    NoConvergence,
}

impl core::fmt::Display for WcsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            WcsError::Unsupported(what) => write!(f, "unsupported WCS: {what}"),
            WcsError::Invalid(what) => write!(f, "invalid WCS: {what}"),
            WcsError::Axes { expected, got } => {
                write!(f, "{got} coordinates for a WCS of {expected} axes")
            }
            WcsError::OutOfDomain => write!(f, "outside the projection's domain"),
            WcsError::NoConvergence => write!(f, "SIP inversion did not converge"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for WcsError {}

/// The celestial part of a WCS: its axes, projection and the rotation
/// between native and celestial spherical coordinates.
#[derive(Debug, Clone, PartialEq)]
struct Sky {
    lon: usize,
    lat: usize,
    projection: Projection,
    /// Celestial longitude and latitude of the native pole, (αₚ, δₚ).
    pole: (f64, f64),
    /// Native longitude of the celestial pole, φₚ (`LONPOLE`).
    lonpole: f64,
}

impl Sky {
    /// Native `(φ, θ)` to celestial `(α, δ)` (Paper II eq. 2).
    fn celestial(&self, phi: f64, theta: f64) -> (f64, f64) {
        let (ap, dp) = self.pole;
        let dphi = phi - self.lonpole;
        let x = sind(theta) * cosd(dp) - cosd(theta) * sind(dp) * cosd(dphi);
        let y = -cosd(theta) * sind(dphi);
        let z = sind(theta) * sind(dp) + cosd(theta) * cosd(dp) * cosd(dphi);
        let mut alpha = ap + atan2d(y, x);
        // As WCSLIB: the sign of the pole's longitude, within one turn.
        if ap >= 0.0 {
            if alpha < 0.0 {
                alpha += 360.0;
            }
        } else if alpha > 0.0 {
            alpha -= 360.0;
        }
        if alpha > 360.0 {
            alpha -= 360.0;
        } else if alpha < -360.0 {
            alpha += 360.0;
        }
        (alpha, atan2d(z, libm::hypot(x, y)))
    }

    /// Celestial `(α, δ)` to native `(φ, θ)` (Paper II eq. 5), φ in
    /// [-180°, 180°].
    fn native(&self, alpha: f64, delta: f64) -> (f64, f64) {
        let (ap, dp) = self.pole;
        let da = alpha - ap;
        let x = sind(delta) * cosd(dp) - cosd(delta) * sind(dp) * cosd(da);
        let y = -cosd(delta) * sind(da);
        let z = sind(delta) * sind(dp) + cosd(delta) * cosd(dp) * cosd(da);
        let mut phi = self.lonpole + atan2d(y, x);
        while phi > 180.0 {
            phi -= 360.0;
        }
        while phi < -180.0 {
            phi += 360.0;
        }
        (phi, atan2d(z, libm::hypot(x, y)))
    }
}

/// The celestial coordinates of the native pole, (αₚ, δₚ), for reference
/// point (α₀, δ₀) at native (0, θ₀), with φₚ = `lonpole` and `latpole` to
/// choose between two solutions (Paper II §2.4, as WCSLIB's `celset`).
fn native_pole(
    (a0, d0): (f64, f64),
    theta0: f64,
    lonpole: f64,
    latpole: f64,
) -> Result<(f64, f64), WcsError> {
    if theta0 == 90.0 {
        return Ok((a0, d0));
    }
    let x = cosd(theta0) * cosd(lonpole);
    let y = sind(theta0);
    let z = libm::hypot(x, y);
    let dp = if z == 0.0 {
        if sind(d0) != 0.0 {
            return Err(WcsError::Invalid(
                "no celestial pole fits CRVAL and LONPOLE",
            ));
        }
        latpole
    } else {
        let ratio = sind(d0) / z;
        if ratio.abs() > 1.0 {
            return Err(WcsError::Invalid(
                "no celestial pole fits CRVAL and LONPOLE",
            ));
        }
        let u = atan2d(y, x);
        let v = libm::acos(ratio) * super::projection::R2D;
        let wrap = |a: f64| {
            if a > 180.0 {
                a - 360.0
            } else if a < -180.0 {
                a + 360.0
            } else {
                a
            }
        };
        let (p1, p2) = (wrap(u + v), wrap(u - v));
        let ok = |p: f64| p.abs() < 90.0 + TOLERANCE;
        let dp = match (ok(p1), ok(p2)) {
            (true, true) => {
                if (p1 - latpole).abs() < (p2 - latpole).abs() {
                    p1
                } else {
                    p2
                }
            }
            (true, false) => p1,
            (false, true) => p2,
            (false, false) => {
                return Err(WcsError::Invalid(
                    "no celestial pole fits CRVAL and LONPOLE",
                ))
            }
        };
        dp.clamp(-90.0, 90.0)
    };
    let z = cosd(dp) * cosd(d0);
    let mut ap = if z.abs() < TOLERANCE {
        if cosd(d0).abs() < TOLERANCE {
            a0
        } else if dp > 0.0 {
            a0 + lonpole - 180.0
        } else {
            a0 - lonpole
        }
    } else {
        let x = (sind(theta0) - sind(dp) * sind(d0)) / z;
        let y = sind(lonpole) * cosd(theta0) / cosd(d0);
        if x == 0.0 && y == 0.0 {
            return Err(WcsError::Invalid(
                "no celestial pole fits CRVAL and LONPOLE",
            ));
        }
        a0 - atan2d(y, x)
    };
    // As WCSLIB: the same sign as the reference point's longitude.
    if a0 >= 0.0 {
        if ap < 0.0 {
            ap += 360.0;
        } else if ap > 360.0 {
            ap -= 360.0;
        }
    } else if ap > 0.0 {
        ap -= 360.0;
    } else if ap < -360.0 {
        ap += 360.0;
    }
    Ok((ap, dp))
}

/// The value of a SIP polynomial at `(u, v)`: Σ `A_p_q` uᵖ v^q.
fn sip_value(poly: &SipPolynomial, u: f64, v: f64) -> f64 {
    let n = poly.order + 1;
    let (mut pu, mut pv) = (vec![1.0; n], vec![1.0; n]);
    for k in 1..n {
        pu[k] = pu[k - 1] * u;
        pv[k] = pv[k - 1] * v;
    }
    poly.coefficients
        .iter()
        .map(|&(p, q, c)| c * pu[p] * pv[q])
        .sum()
}

/// The partial derivatives of a SIP polynomial, `(∂/∂u, ∂/∂v)`.
fn sip_gradient(poly: &SipPolynomial, u: f64, v: f64) -> (f64, f64) {
    let n = poly.order + 1;
    let (mut pu, mut pv) = (vec![1.0; n], vec![1.0; n]);
    for k in 1..n {
        pu[k] = pu[k - 1] * u;
        pv[k] = pv[k - 1] * v;
    }
    poly.coefficients
        .iter()
        .fold((0.0, 0.0), |(du, dv), &(p, q, c)| {
            let du = if p > 0 {
                du + c * p as f64 * pu[p - 1] * pv[q]
            } else {
                du
            };
            let dv = if q > 0 {
                dv + c * q as f64 * pu[p] * pv[q - 1]
            } else {
                dv
            };
            (du, dv)
        })
}

/// The factor from a celestial `CUNITi` to degrees.
fn celestial_scale(unit: &str) -> Result<f64, WcsError> {
    Ok(match unit {
        "" | "deg" | "DEG" | "Deg" | "degree" | "degrees" => 1.0,
        "arcmin" => 1.0 / 60.0,
        "arcsec" => 1.0 / 3600.0,
        "mas" => 1.0 / 3.6e6,
        "rad" => super::projection::R2D,
        _ => {
            return Err(WcsError::Unsupported(
                "a celestial CUNITi other than deg, arcmin, arcsec, mas or rad",
            ))
        }
    })
}

/// The factor from a spectral axis's `CUNITi` to its SI unit, as WCSLIB
/// gives spectral world coordinates; `None` for an axis that isn't spectral.
fn spectral_scale(kind: &str, unit: &str) -> Option<Result<f64, WcsError>> {
    let unsupported = Err(WcsError::Unsupported(
        "a spectral CUNITi this module can't convert to SI",
    ));
    let scale = match kind {
        "FREQ" => match unit {
            "" | "Hz" => Ok(1.0),
            "kHz" => Ok(1e3),
            "MHz" => Ok(1e6),
            "GHz" => Ok(1e9),
            _ => unsupported,
        },
        "WAVE" | "AWAV" => match unit {
            "" | "m" => Ok(1.0),
            "km" => Ok(1e3),
            "cm" => Ok(1e-2),
            "mm" => Ok(1e-3),
            "um" => Ok(1e-6),
            "nm" => Ok(1e-9),
            "Angstrom" => Ok(1e-10),
            _ => unsupported,
        },
        "VRAD" | "VOPT" | "VELO" => match unit {
            "" | "m/s" | "m s-1" => Ok(1.0),
            "km/s" | "km s-1" => Ok(1e3),
            _ => unsupported,
        },
        "ENER" => match unit {
            "" | "J" => Ok(1.0),
            _ => unsupported,
        },
        "WAVN" => match unit {
            "" | "/m" | "m-1" => Ok(1.0),
            _ => unsupported,
        },
        "ZOPT" | "BETA" => match unit {
            "" => Ok(1.0),
            _ => unsupported,
        },
        _ => return None,
    };
    Some(scale)
}

/// Pixel ↔ world transformations for one WCS.
///
/// Built from a [`WcsKeys`] by [`Wcs::new`]; [`Wcs::pixel_to_world`] and
/// [`Wcs::world_to_pixel`] convert one point, one coordinate per WCS axis.
/// Pixels are FITS pixel coordinates, counted from 1 (the centre of the
/// first pixel is 1.0). World coordinates are as WCSLIB (and so astropy)
/// gives them: celestial longitude and latitude in degrees in the header's
/// own frame (no conversion between frames), spectral coordinates in SI
/// units (Hz, m, m/s), other axes in their `CUNITi`.
///
/// Computed:
/// - the linear part (`CDi_j`, `PCi_j` × `CDELTi` or `CROTAi`), coupling
///   any axes;
/// - SIP distortion (Shupe et al. 2005) on pixel axes 1 and 2, every
///   coefficient of `A`/`B` up to the order, the low-order ones included.
///   World to pixel inverts `A`/`B` by Newton iteration to 1e-10 px, as
///   astropy's `all_world2pix`, starting from `AP`/`BP` when the header
///   gives both ([`Wcs::world_to_pixel_sip_inverse`] gives `AP`/`BP`
///   alone);
/// - the celestial projections `TAN`, `SIN` (with the `PV2_1`/`PV2_2`
///   slant), `ARC`, `ZEA`, `STG`, `CAR`, `MER`, `CEA` (`PV2_1`) and `AIT`
///   (Paper II), with the full spherical rotation and Paper II's `LONPOLE`
///   and `LATPOLE` defaults (`PV1_3`/`PV1_4` stand for them when absent);
/// - linear axes, and spectral axes (`FREQ`, `WAVE`, `AWAV`, `VRAD`,
///   `VOPT`, `VELO`, `ZOPT`, `BETA`, `ENER`, `WAVN`) as linear in their own
///   type, scaled to SI from `CUNITi`.
///
/// Refused, with [`WcsError::Unsupported`]: other projections (`AZP`,
/// `ZPN`, `TPV`, `HPX`, conics, …), non-linear spectral algorithms
/// (`FREQ-F2W`, `WAVE-LOG`, …) and other `-XXX` algorithm codes, `-TAB`,
/// moving the reference point off the native origin (`PV1_1`/`PV1_2`), any
/// projection parameter a projection doesn't take, a celestial axis without
/// its partner, and the lookup-table distortions of Paper IV and
/// `D2IMDIS` (which [`WcsKeys::distortion`] lists).
#[derive(Debug, Clone, PartialEq)]
pub struct Wcs {
    n: usize,
    crpix: Vec<f64>,
    /// The CD matrix, row-major, in each axis's `CUNITi`.
    cd: Vec<f64>,
    /// Its inverse.
    cd_inverse: Vec<f64>,
    /// `CRVALi`, in each axis's `CUNITi`.
    crval: Vec<f64>,
    /// The factor from each axis's `CUNITi` to its world unit.
    scale: Vec<f64>,
    sky: Option<Sky>,
    sip: Option<super::Sip>,
}

/// The inverse of `n` × `n` row-major `m`, by Gauss-Jordan elimination with
/// partial pivoting.
fn invert(m: &[f64], n: usize) -> Option<Vec<f64>> {
    let mut a = m.to_vec();
    let mut inv = vec![0.0; n * n];
    for i in 0..n {
        inv[i * n + i] = 1.0;
    }
    for col in 0..n {
        let pivot = (col..n).max_by(|&i, &j| {
            a[i * n + col]
                .abs()
                .partial_cmp(&a[j * n + col].abs())
                .unwrap_or(core::cmp::Ordering::Equal)
        })?;
        let p = a[pivot * n + col];
        if p == 0.0 || !p.is_finite() {
            return None;
        }
        for k in 0..n {
            a.swap(col * n + k, pivot * n + k);
            inv.swap(col * n + k, pivot * n + k);
        }
        for k in 0..n {
            a[col * n + k] /= p;
            inv[col * n + k] /= p;
        }
        for row in 0..n {
            if row != col {
                let f = a[row * n + col];
                if f != 0.0 {
                    for k in 0..n {
                        a[row * n + k] -= f * a[col * n + k];
                        inv[row * n + k] -= f * inv[col * n + k];
                    }
                }
            }
        }
    }
    Some(inv)
}

impl Wcs {
    /// The transformations of `keys`, or why they can't be computed.
    pub fn new(keys: &WcsKeys) -> Result<Wcs, WcsError> {
        let n = keys.naxis();
        if n == 0 {
            return Err(WcsError::Invalid("no WCS axes"));
        }
        if !keys.distortion.is_empty() {
            return Err(WcsError::Unsupported(
                "lookup-table distortion (CPDISja, CQDISia, D2IMDISi)",
            ));
        }
        let cd_inverse = invert(&keys.cd, n)
            .ok_or(WcsError::Invalid("the linear transformation is singular"))?;

        let mut scale = Vec::with_capacity(n);
        for (i, (ctype, cunit)) in keys.ctype.iter().zip(&keys.cunit).enumerate() {
            let celestial = keys
                .celestial
                .as_ref()
                .is_some_and(|c| i == c.lon || i == c.lat);
            if celestial {
                scale.push(celestial_scale(cunit)?);
                continue;
            }
            if (is_longitude(ctype) || is_latitude(ctype)) && projection_code(ctype).is_some() {
                return Err(WcsError::Unsupported(
                    "a celestial axis without its partner, or with a different projection",
                ));
            }
            if ctype.len() > 5 && ctype.as_bytes()[4] == b'-' {
                return Err(WcsError::Unsupported(
                    "a non-linear axis algorithm (such as -F2W, -LOG or -TAB)",
                ));
            }
            scale.push(spectral_scale(axis_type(ctype), cunit).unwrap_or(Ok(1.0))?);
        }

        // PVi_m: the latitude axis's go to the projection; the longitude
        // axis's may only restate the defaults or give LONPOLE/LATPOLE.
        let mut lonpole = keys.lonpole;
        let mut latpole = keys.latpole;
        let sky =
            match &keys.celestial {
                None => {
                    if !keys.pv.is_empty() {
                        return Err(WcsError::Unsupported("PVi_m on non-celestial axes"));
                    }
                    None
                }
                Some(c) => {
                    let mut lat_max = None;
                    for pv in &keys.pv {
                        if pv.axis == c.lat + 1 {
                            lat_max = lat_max.max(Some(pv.m));
                        } else if pv.axis == c.lon + 1 {
                            match pv.m {
                                0 | 1 if pv.value == 0.0 => {}
                                2 => {}
                                3 => lonpole = lonpole.or(Some(pv.value)),
                                4 => latpole = latpole.or(Some(pv.value)),
                                _ => return Err(WcsError::Unsupported(
                                    "PV1_1/PV1_2 moving the reference point off the native origin",
                                )),
                            }
                        } else {
                            return Err(WcsError::Unsupported("PVi_m on non-celestial axes"));
                        }
                    }
                    let pv = |m: usize| {
                        keys.pv
                            .iter()
                            .find(|p| p.axis == c.lat + 1 && p.m == m)
                            .map(|p| p.value)
                    };
                    let projection = Projection::new(&c.projection, pv, lat_max)?;
                    let theta0 = projection.theta0();
                    // PV1_2 may only restate θ₀.
                    if keys
                        .pv
                        .iter()
                        .any(|p| p.axis == c.lon + 1 && p.m == 2 && p.value != theta0)
                    {
                        return Err(WcsError::Unsupported(
                            "PV1_1/PV1_2 moving the reference point off the native origin",
                        ));
                    }
                    let a0 = keys.crval[c.lon] * scale[c.lon];
                    let d0 = keys.crval[c.lat] * scale[c.lat];
                    let lonpole = lonpole.unwrap_or(if d0 < theta0 { 180.0 } else { 0.0 });
                    let pole = native_pole((a0, d0), theta0, lonpole, latpole.unwrap_or(90.0))?;
                    Some(Sky {
                        lon: c.lon,
                        lat: c.lat,
                        projection,
                        pole,
                        lonpole,
                    })
                }
            };
        if keys.sip.is_some() && n < 2 {
            return Err(WcsError::Invalid("SIP distortion needs two pixel axes"));
        }

        Ok(Wcs {
            n,
            crpix: keys.crpix.clone(),
            cd: keys.cd.clone(),
            cd_inverse,
            crval: keys.crval.clone(),
            scale,
            sky,
            sip: keys.sip.clone(),
        })
    }

    /// The number of WCS axes: the length of the pixel and world
    /// coordinates.
    pub fn naxis(&self) -> usize {
        self.n
    }

    /// The celestial projection, when the WCS has celestial axes.
    pub fn projection(&self) -> Option<Projection> {
        self.sky.as_ref().map(|s| s.projection)
    }

    /// The 0-based longitude and latitude axes, when celestial.
    pub fn celestial_axes(&self) -> Option<(usize, usize)> {
        self.sky.as_ref().map(|s| (s.lon, s.lat))
    }

    /// The celestial longitude and latitude of the native pole, (αₚ, δₚ),
    /// in degrees. δₚ is what WCSLIB reports as the effective `LATPOLE`.
    pub fn native_pole(&self) -> Option<(f64, f64)> {
        self.sky.as_ref().map(|s| s.pole)
    }

    /// The native longitude of the celestial pole, φₚ: `LONPOLE` or its
    /// Paper II default.
    pub fn lonpole(&self) -> Option<f64> {
        self.sky.as_ref().map(|s| s.lonpole)
    }

    fn check(&self, coordinates: &[f64]) -> Result<(), WcsError> {
        if coordinates.len() == self.n {
            Ok(())
        } else {
            Err(WcsError::Axes {
                expected: self.n,
                got: coordinates.len(),
            })
        }
    }

    /// The world coordinates of FITS pixel `pixel` (1-based, one per WCS
    /// axis).
    pub fn pixel_to_world(&self, pixel: &[f64]) -> Result<Vec<f64>, WcsError> {
        self.check(pixel)?;
        let n = self.n;
        let mut d: Vec<f64> = pixel.iter().zip(&self.crpix).map(|(p, c)| p - c).collect();
        if let Some(sip) = &self.sip {
            let (u, v) = (d[0], d[1]);
            d[0] += sip_value(&sip.a, u, v);
            d[1] += sip_value(&sip.b, u, v);
        }
        let x: Vec<f64> = (0..n)
            .map(|i| (0..n).map(|j| self.cd[i * n + j] * d[j]).sum())
            .collect();
        let mut world: Vec<f64> = (0..n)
            .map(|i| (self.crval[i] + x[i]) * self.scale[i])
            .collect();
        if let Some(sky) = &self.sky {
            let px = x[sky.lon] * self.scale[sky.lon];
            let py = x[sky.lat] * self.scale[sky.lat];
            let (phi, theta) = sky.projection.inverse(px, py)?;
            let (alpha, delta) = sky.celestial(phi, theta);
            world[sky.lon] = alpha;
            world[sky.lat] = delta;
        }
        Ok(world)
    }

    /// The FITS pixel (1-based, one coordinate per WCS axis) of world
    /// coordinates `world`. With SIP distortion this inverts `A`/`B` by
    /// Newton iteration to 1e-10 px, as astropy's `all_world2pix` does,
    /// starting from the header's `AP`/`BP` inverse when it gives both; see
    /// [`Wcs::world_to_pixel_sip_inverse`] for `AP`/`BP` alone.
    pub fn world_to_pixel(&self, world: &[f64]) -> Result<Vec<f64>, WcsError> {
        self.to_pixel(world, true)
    }

    /// As [`Wcs::world_to_pixel`], but with SIP distortion and `AP`/`BP`
    /// given, the header's `AP`/`BP` inverse as it is, without refining it
    /// on `A`/`B`: only as accurate as the header's fit (astropy's
    /// `sip_foc2pix` of `wcs_world2pix`). Without `AP`/`BP` it is
    /// `world_to_pixel`.
    pub fn world_to_pixel_sip_inverse(&self, world: &[f64]) -> Result<Vec<f64>, WcsError> {
        self.to_pixel(world, false)
    }

    /// World to pixel; `refine` refines a SIP `AP`/`BP` inverse on `A`/`B`.
    fn to_pixel(&self, world: &[f64], refine: bool) -> Result<Vec<f64>, WcsError> {
        self.check(world)?;
        let n = self.n;
        let mut x: Vec<f64> = (0..n)
            .map(|i| world[i] / self.scale[i] - self.crval[i])
            .collect();
        if let Some(sky) = &self.sky {
            let (phi, theta) = sky.native(world[sky.lon], world[sky.lat]);
            let (px, py) = sky.projection.forward(phi, theta)?;
            x[sky.lon] = px / self.scale[sky.lon];
            x[sky.lat] = py / self.scale[sky.lat];
        }
        let mut d: Vec<f64> = (0..n)
            .map(|i| (0..n).map(|j| self.cd_inverse[i * n + j] * x[j]).sum())
            .collect();
        if let Some(sip) = &self.sip {
            let (uu, vv) = (d[0], d[1]);
            let inverse = match (&sip.ap, &sip.bp) {
                (Some(ap), Some(bp)) => {
                    Some((uu + sip_value(ap, uu, vv), vv + sip_value(bp, uu, vv)))
                }
                _ => None,
            };
            let (u, v) = match (inverse, refine) {
                (Some(start), false) => start,
                (start, _) => sip_newton(sip, uu, vv, start.unwrap_or((uu, vv)))?,
            };
            d[0] = u;
            d[1] = v;
        }
        Ok(d.iter().zip(&self.crpix).map(|(d, c)| d + c).collect())
    }
}

/// `(u, v)` with `u + A(u, v) = uu` and `v + B(u, v) = vv`, by Newton's
/// method from `start`.
fn sip_newton(
    sip: &super::Sip,
    uu: f64,
    vv: f64,
    start: (f64, f64),
) -> Result<(f64, f64), WcsError> {
    let (mut u, mut v) = start;
    for _ in 0..100 {
        let fu = u + sip_value(&sip.a, u, v) - uu;
        let fv = v + sip_value(&sip.b, u, v) - vv;
        let (au, av) = sip_gradient(&sip.a, u, v);
        let (bu, bv) = sip_gradient(&sip.b, u, v);
        let (j11, j12, j21, j22) = (1.0 + au, av, bu, 1.0 + bv);
        let det = j11 * j22 - j12 * j21;
        if det == 0.0 || !det.is_finite() {
            return Err(WcsError::NoConvergence);
        }
        let du = (j22 * fu - j12 * fv) / det;
        let dv = (j11 * fv - j21 * fu) / det;
        u -= du;
        v -= dv;
        if libm::hypot(du, dv) <= 1e-12 * (1.0 + libm::hypot(u, v)) {
            return Ok((u, v));
        }
    }
    Err(WcsError::NoConvergence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::Card;
    use crate::value::Value;
    use alloc::string::String;

    fn wcs(entries: &[(&str, Value)]) -> Result<Wcs, WcsError> {
        let cards: Vec<Card> = entries
            .iter()
            .map(|(k, v)| Card::new(k, v.clone()).unwrap())
            .collect();
        Wcs::new(&WcsKeys::from_cards(&cards, None).unwrap().unwrap())
    }

    fn text(s: &str) -> Value {
        Value::String(String::from(s))
    }

    /// Spectral axes come out in SI units, from their CUNIT; other linear
    /// axes in their own.
    #[test]
    fn spectral_units_are_scaled_to_si() {
        let cases = [
            ("FREQ", "GHz", 1e9),
            ("WAVE", "Angstrom", 1e-10),
            ("VOPT", "km/s", 1e3),
            ("DETX", "mm", 1.0),
        ];
        for (ctype, unit, factor) in cases {
            let w = wcs(&[
                ("NAXIS", Value::Integer(1)),
                ("CTYPE1", text(ctype)),
                ("CUNIT1", text(unit)),
                ("CRPIX1", Value::Float(2.0)),
                ("CRVAL1", Value::Float(5.0)),
                ("CDELT1", Value::Float(0.5)),
            ])
            .unwrap();
            let world = w.pixel_to_world(&[4.0]).unwrap();
            assert!(
                (world[0] - 6.0 * factor).abs() <= 1e-15 * 6.0 * factor,
                "{ctype}"
            );
            let pixel = w.world_to_pixel(&world).unwrap();
            assert!((pixel[0] - 4.0).abs() < 1e-12, "{ctype}");
        }
    }

    /// Non-linear axis algorithms, unknown spectral units, unpaired
    /// celestial axes and lookup-table distortion are refused.
    #[test]
    fn what_is_not_computed_is_refused() {
        let one = |ctype: &str, unit: &str| {
            wcs(&[
                ("NAXIS", Value::Integer(1)),
                ("CTYPE1", text(ctype)),
                ("CUNIT1", text(unit)),
            ])
        };
        for ctype in ["WAVE-F2W", "FREQ-LOG", "WAVE-TAB", "VELO-LSR", "RA---TAN"] {
            assert!(
                matches!(one(ctype, ""), Err(WcsError::Unsupported(_))),
                "{ctype}"
            );
        }
        assert!(matches!(
            one("FREQ", "furlong"),
            Err(WcsError::Unsupported(_))
        ));
        let distorted = wcs(&[
            ("NAXIS", Value::Integer(2)),
            ("CTYPE1", text("RA---TAN")),
            ("CTYPE2", text("DEC--TAN")),
            ("CPDIS1", text("LOOKUP")),
        ]);
        assert!(matches!(distorted, Err(WcsError::Unsupported(_))));
        let mixed = wcs(&[
            ("NAXIS", Value::Integer(2)),
            ("CTYPE1", text("RA---TAN")),
            ("CTYPE2", text("DEC--SIN")),
        ]);
        assert!(matches!(mixed, Err(WcsError::Unsupported(_))));
    }

    /// Celestial CUNITs other than degrees scale the linear part and CRVAL.
    #[test]
    fn celestial_units_scale_to_degrees() {
        let w = wcs(&[
            ("NAXIS", Value::Integer(2)),
            ("CTYPE1", text("RA---TAN")),
            ("CTYPE2", text("DEC--TAN")),
            ("CUNIT1", text("arcsec")),
            ("CUNIT2", text("arcsec")),
            ("CRVAL1", Value::Float(36000.0)),
            ("CRVAL2", Value::Float(7200.0)),
            ("CDELT1", Value::Float(-1.0)),
            ("CDELT2", Value::Float(1.0)),
        ])
        .unwrap();
        let world = w.pixel_to_world(&[0.0, 0.0]).unwrap();
        assert!((world[0] - 10.0).abs() < 1e-12 && (world[1] - 2.0).abs() < 1e-12);
        // One pixel east is one arcsecond: 1"/cos δ of right ascension.
        let east = w.pixel_to_world(&[-1.0, 0.0]).unwrap();
        let arcsec = (east[0] - 10.0) * cosd(2.0) * 3600.0;
        assert!((arcsec - 1.0).abs() < 1e-6, "{east:?}");
        let pixel = w.world_to_pixel(&east).unwrap();
        assert!(
            (pixel[0] + 1.0).abs() < 1e-9 && pixel[1].abs() < 1e-9,
            "{pixel:?}"
        );
    }
}
