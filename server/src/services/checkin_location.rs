use crate::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Point {
    pub latitude: f64,
    pub longitude: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> LocationSettings {
        LocationSettings { enabled: true, center: Some(Point { latitude: 23.0, longitude: 113.0 }), radius: Some(100.0) }
    }

    #[test]
    fn classifies_error_circle_not_just_its_center() {
        let cfg = config();
        let mut reading = Reading { point: cfg.center.clone().unwrap(), accuracy: 100.0, timestamp: 500_000 };
        assert!(cfg.verify(&reading, reading.timestamp).is_ok());
        reading.point.latitude += 0.0007; // ~78 m away
        let error = cfg.verify(&reading, reading.timestamp).unwrap_err();
        assert!(error.to_string().contains("精度不足"));
        reading.point.latitude += 0.002;
        assert!(cfg.verify(&reading, reading.timestamp).unwrap_err().to_string().contains("不在"));
    }

    #[test]
    fn rejects_stale_future_invalid_and_disabled_readings() {
        let cfg = config();
        let mut r = Reading { point: cfg.center.clone().unwrap(), accuracy: 1.0, timestamp: 500_000 };
        assert!(cfg.verify(&r, 620_001).is_err());
        assert!(cfg.verify(&r, 469_999).is_err());
        assert!(LocationSettings::default().verify(&r, 500_000).is_err());
        r.accuracy = -1.0;
        assert!(cfg.verify(&r, 500_000).is_err());
        r.accuracy = 1.0;
        r.point.latitude = 91.0;
        assert!(cfg.verify(&r, 500_000).is_err());
    }
}

impl Point {
    fn validate(&self) -> AppResult<()> {
        if !(-90.0..=90.0).contains(&self.latitude) || !(-180.0..=180.0).contains(&self.longitude) {
            return Err(AppError::bad_request("定位坐标无效，请重新取位"));
        }
        Ok(())
    }

    fn distance_m(&self, other: &Point) -> f64 {
        let lat = ((self.latitude - other.latitude).to_radians() / 2.0).sin();
        let lon = ((self.longitude - other.longitude).to_radians() / 2.0).sin();
        let h = lat * lat + self.latitude.to_radians().cos() * other.latitude.to_radians().cos() * lon * lon;
        12_742_000.0 * h.clamp(0.0, 1.0).sqrt().asin()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LocationSettings {
    pub enabled: bool,
    pub center: Option<Point>,
    pub radius: Option<f64>,
}

#[derive(Deserialize)]
pub struct Reading {
    #[serde(flatten)]
    point: Point,
    accuracy: f64,
    timestamp: i64,
}

impl LocationSettings {
    pub fn validate(&self) -> AppResult<()> {
        if let Some(center) = &self.center { center.validate()?; }
        if self.radius.is_some_and(|r| !r.is_finite() || r <= 0.0) {
            return Err(AppError::bad_request("签到半径必须大于 0 米"));
        }
        if self.enabled && (self.center.is_none() || self.radius.is_none()) {
            return Err(AppError::bad_request("请先在值班室获取中心点并设置签到半径"));
        }
        Ok(())
    }

    pub fn verify(&self, reading: &Reading, now_ms: i64) -> AppResult<()> {
        let (true, Some(center), Some(radius)) = (self.enabled, &self.center, self.radius) else {
            return Err(AppError::forbidden("尚未启用定位签到"));
        };
        reading.point.validate()?;
        // Use wall time, independently of the administrator's attendance clock.
        if !(now_ms - 120_000..=now_ms + 30_000).contains(&reading.timestamp) {
            return Err(AppError::bad_request("定位读数已过期或手机时间不准，请重新定位"));
        }
        if !reading.accuracy.is_finite() || reading.accuracy < 0.0 {
            return Err(AppError::bad_request("定位精度无效，请重新定位"));
        }
        let distance = center.distance_m(&reading.point);
        if distance - reading.accuracy > radius {
            return Err(AppError::bad_request("不在值班室签到范围内"));
        }
        if distance + reading.accuracy > radius {
            return Err(AppError::bad_request("定位精度不足，暂时无法确认。请重试或使用 IP 签到"));
        }
        Ok(())
    }
}
