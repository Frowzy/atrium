//! Fixed-point trigonometry: sin/cos of whole degrees, scaled by 16384.

const SIN_Q1: [i32; 91] = [
    0, 286, 572, 857, 1143, 1428, 1713, 1997, 2280, 2563, 2845, 3126, 3406, 3686, 3964, 4240, 4516, 4790, 5063,
    5334, 5604, 5872, 6138, 6402, 6664, 6924, 7182, 7438, 7692, 7943, 8192, 8438, 8682, 8923, 9162, 9397, 9630,
    9860, 10087, 10311, 10531, 10749, 10963, 11174, 11381, 11585, 11786, 11982, 12176, 12365, 12551, 12733,
    12911, 13085, 13255, 13421, 13583, 13741, 13894, 14044, 14189, 14330, 14466, 14598, 14726, 14849, 14968,
    15082, 15191, 15296, 15396, 15491, 15582, 15668, 15749, 15826, 15897, 15964, 16026, 16083, 16135, 16182,
    16225, 16262, 16294, 16322, 16344, 16362, 16374, 16382, 16384,
];

pub const ONE: i64 = 16384;

/// sin(degrees) * 16384.
pub fn sin_deg(deg: i32) -> i64 {
    let d = deg.rem_euclid(360);
    let v = match d {
        0..=90 => SIN_Q1[d as usize],
        91..=180 => SIN_Q1[(180 - d) as usize],
        181..=270 => -SIN_Q1[(d - 180) as usize],
        _ => -SIN_Q1[(360 - d) as usize],
    };
    v as i64
}

/// cos(degrees) * 16384.
pub fn cos_deg(deg: i32) -> i64 {
    sin_deg(deg + 90)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quadrants() {
        assert_eq!(sin_deg(0), 0);
        assert_eq!(sin_deg(90), ONE);
        assert_eq!(sin_deg(180), 0);
        assert_eq!(sin_deg(270), -ONE);
        assert_eq!(cos_deg(0), ONE);
        assert_eq!(cos_deg(180), -ONE);
        assert_eq!(sin_deg(-90), -ONE);
        assert_eq!(sin_deg(450), ONE);
        assert_eq!(sin_deg(30), 8192);
    }
}
