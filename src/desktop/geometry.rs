use super::{DesktopError, MonitorInfo, NormPoint, Rect};

/// Logical coordinates are local to one monitor. Dividing global offsets by a
/// monitor's scale would move the origin at every mixed-DPI boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalPoint {
    pub monitor_id: String,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone)]
pub struct CoordinateMapper {
    monitors: Vec<MonitorInfo>,
    desktop: Rect,
}

impl Rect {
    fn validate(self) -> Result<(), DesktopError> {
        if self.width == 0
            || self.height == 0
            || self.x.checked_add_unsigned(self.width - 1).is_none()
            || self.y.checked_add_unsigned(self.height - 1).is_none()
        {
            return Err(DesktopError::InvalidInput(format!("bounds {self:?}")));
        }
        Ok(())
    }

    /// Infer a Wayland scale from integer logical dimensions. Prefer the
    /// fractional-scale protocol's 1/120 steps only when both axes round-trip.
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn output_scale(self, (width, height): (u32, u32)) -> Option<f64> {
        if width == 0 || height == 0 || self.width == 0 || self.height == 0 {
            return None;
        }
        let sx = f64::from(width) / f64::from(self.width);
        let sy = f64::from(height) / f64::from(self.height);
        if (sx - sy).abs() > 0.1 {
            return None;
        }
        let inferred = (sx + sy) * 0.5;
        let scale = (inferred * 120.).round() / 120.;
        if scale > 0.
            && (f64::from(width) / scale).round() == f64::from(self.width)
            && (f64::from(height) / scale).round() == f64::from(self.height)
        {
            Some(scale)
        } else {
            Some(inferred)
        }
    }

    /// Map two half-open edges, not an offset and a separately rounded size.
    /// Reject regions that span outputs with different coordinate systems.
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn project_region(self, region: Rect, dest: Rect) -> Option<Rect> {
        let axis = |start: i32, size: u32, pos: i32, len: u32, origin: i32, pixels: u32| {
            let offset = pos.abs_diff(start);
            let end = offset.checked_add(len)?;
            if pos < start || end > size || len == 0 {
                return None;
            }
            let edge = |v: u32| {
                ((u64::from(v) * u64::from(pixels) + u64::from(size / 2)) / u64::from(size)) as u32
            };
            let first = edge(offset);
            let width = edge(end) - first;
            (width > 0).then_some((origin.checked_add_unsigned(first)?, width))
        };
        let (x, width) = axis(
            self.x,
            self.width,
            region.x,
            region.width,
            dest.x,
            dest.width,
        )?;
        let (y, height) = axis(
            self.y,
            self.height,
            region.y,
            region.height,
            dest.y,
            dest.height,
        )?;
        Some(Rect {
            x,
            y,
            width,
            height,
        })
    }

    pub(crate) fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        if !self.contains(x, y) || !other.contains(x, y) {
            return None;
        }
        Some(Self {
            x,
            y,
            width: (self.width - x.abs_diff(self.x)).min(other.width - x.abs_diff(other.x)),
            height: (self.height - y.abs_diff(self.y)).min(other.height - y.abs_diff(other.y)),
        })
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x.abs_diff(self.x) < self.width
            && y.abs_diff(self.y) < self.height
    }
}

impl NormPoint {
    /// Map to integer pixel centers on the original capture, endpoints inclusive.
    pub fn to_pixel(self, bounds: Rect) -> Result<(i32, i32), DesktopError> {
        bounds.validate()?;
        if !(0.0..=1.0).contains(&self.x) || !(0.0..=1.0).contains(&self.y) {
            return Err(DesktopError::InvalidInput(format!("point {self:?}")));
        }
        let axis = |v: f64, start: i32, size: u32| {
            (f64::from(start) + (v * f64::from(size - 1)).round()) as i32
        };
        Ok((
            axis(self.x, bounds.x, bounds.width),
            axis(self.y, bounds.y, bounds.height),
        ))
    }

    pub fn from_pixel(bounds: Rect, x: i32, y: i32) -> Result<Self, DesktopError> {
        bounds.validate()?;
        if !bounds.contains(x, y) {
            return Err(DesktopError::InvalidInput(format!("pixel ({x}, {y})")));
        }
        Ok(Self {
            x: f64::from(x.abs_diff(bounds.x)) / f64::from((bounds.width - 1).max(1)),
            y: f64::from(y.abs_diff(bounds.y)) / f64::from((bounds.height - 1).max(1)),
        })
    }
}

impl CoordinateMapper {
    pub fn new(monitors: Vec<MonitorInfo>) -> Result<Self, DesktopError> {
        let first = monitors
            .first()
            .ok_or_else(|| DesktopError::Unavailable("monitors".into()))?;
        let mut x = first.bounds.x;
        let mut y = first.bounds.y;
        let mut right = x;
        let mut bottom = y;
        for (i, monitor) in monitors.iter().enumerate() {
            let b = monitor.bounds;
            b.validate()?;
            if !monitor.scale_factor.is_finite()
                || monitor.scale_factor <= 0.0
                || monitors[..i].iter().any(|other| other.id == monitor.id)
            {
                return Err(DesktopError::InvalidInput(format!("monitor {monitor:?}")));
            }
            x = x.min(b.x);
            y = y.min(b.y);
            right = right.max(b.x.checked_add_unsigned(b.width - 1).unwrap());
            bottom = bottom.max(b.y.checked_add_unsigned(b.height - 1).unwrap());
        }
        let span = |a: i32, b: i32| {
            a.abs_diff(b)
                .checked_add(1)
                .ok_or_else(|| DesktopError::InvalidInput("desktop extent".into()))
        };
        Ok(Self {
            monitors,
            desktop: Rect {
                x,
                y,
                width: span(x, right)?,
                height: span(y, bottom)?,
            },
        })
    }

    fn monitor(&self, id: &str) -> Result<&MonitorInfo, DesktopError> {
        self.monitors
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| DesktopError::InvalidInput(format!("monitor {id}")))
    }

    pub fn bounds(&self, monitor_id: Option<&str>) -> Result<Rect, DesktopError> {
        match monitor_id {
            Some(id) => Ok(self.monitor(id)?.bounds),
            None => Ok(self.desktop),
        }
    }

    pub fn to_physical(
        &self,
        monitor_id: Option<&str>,
        point: NormPoint,
    ) -> Result<(i32, i32), DesktopError> {
        point.to_pixel(self.bounds(monitor_id)?)
    }

    pub fn to_normalized(
        &self,
        monitor_id: Option<&str>,
        x: i32,
        y: i32,
    ) -> Result<NormPoint, DesktopError> {
        NormPoint::from_pixel(self.bounds(monitor_id)?, x, y)
    }

    pub fn to_logical(
        &self,
        monitor_id: Option<&str>,
        point: NormPoint,
    ) -> Result<LogicalPoint, DesktopError> {
        let (x, y) = self.to_physical(monitor_id, point)?;
        let monitor = match monitor_id {
            Some(id) => self.monitor(id)?,
            None => self
                .monitors
                .iter()
                .find(|m| m.bounds.contains(x, y))
                .ok_or_else(|| DesktopError::InvalidInput(format!("display gap ({x}, {y})")))?,
        };
        Ok(LogicalPoint {
            monitor_id: monitor.id.clone(),
            x: f64::from(x.abs_diff(monitor.bounds.x)) / monitor.scale_factor,
            y: f64::from(y.abs_diff(monitor.bounds.y)) / monitor.scale_factor,
        })
    }

    pub fn from_logical(
        &self,
        monitor_id: Option<&str>,
        point: &LogicalPoint,
    ) -> Result<NormPoint, DesktopError> {
        let m = self.monitor(&point.monitor_id)?;
        let axis = |v: f64, start: i32, size: u32| {
            let px = (v * m.scale_factor).round();
            if v < 0.0 || !(0.0..f64::from(size)).contains(&px) {
                return Err(DesktopError::InvalidInput(format!(
                    "logical point {point:?}"
                )));
            }
            Ok((f64::from(start) + px) as i32)
        };
        self.to_normalized(
            monitor_id,
            axis(point.x, m.bounds.x, m.bounds.width)?,
            axis(point.y, m.bounds.y, m.bounds.height)?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_pixel_axis_is_well_defined() {
        let b = Rect {
            x: -1,
            y: -2,
            width: 1,
            height: 1,
        };
        assert_eq!(NormPoint { x: 1.0, y: 1.0 }.to_pixel(b).unwrap(), (-1, -2));
        assert_eq!(
            NormPoint::from_pixel(b, -1, -2).unwrap(),
            NormPoint { x: 0.0, y: 0.0 }
        );
        assert!(
            NormPoint {
                x: f64::NAN,
                y: 0.5
            }
            .to_pixel(b)
            .is_err()
        );
        assert!(
            NormPoint { x: 0.0, y: 0.5 }
                .to_pixel(Rect { width: 0, ..b })
                .is_err()
        );
    }

    #[test]
    fn virtual_bounds_reject_overflow() {
        let monitor = |x: i32| MonitorInfo {
            id: x.to_string(),
            bounds: Rect {
                x,
                y: 0,
                width: 1,
                height: 1,
            },
            scale_factor: 1.0,
            primary: false,
            work_area: None,
        };
        assert!(CoordinateMapper::new(vec![monitor(i32::MIN), monitor(i32::MAX)]).is_err());
    }
}
