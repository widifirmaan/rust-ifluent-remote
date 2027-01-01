//! Display geometry per Apple product identifier: diagonal size in inches,
//! native resolution, and display corner radius.
//!
//! Data source: `aryansbtloe/apple-device-screen-specs` (data/devices.json):
//! - `diagonal_in` and `resolution_px` come from Apple Tech Specs pages.
//! - `corner_radius_pt` is the simulator-measured `UIScreen._displayCornerRadius`
//!   (Xcode Simulator probe, marked "unofficial" in the dataset because Apple
//!   does not publish it) and `logical_resolution_pt` is `UIScreen.bounds`.
//!
//! The renderer turns inches into design pixels and the radius into a ratio of
//! the screen's short side so the frame matches the attached model at any size.

/// Design pixels per physical inch, calibrated so a 6.9" iPhone fills the
/// 1704 px stage height of the 1280x1920 portrait design frame.
pub const DESIGN_PX_PER_INCH: f32 = 272.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeviceSpec {
    pub name: &'static str,
    pub inches: f32,
    pub width_px: u32,
    pub height_px: u32,
    pub radius_pt: f32,
    /// Portrait short side in points (`UIScreen.bounds.width`), used as the
    /// denominator of the corner-radius ratio.
    pub point_width: f32,
    pub tablet: bool,
}

impl DeviceSpec {
    /// Portrait width / height.
    pub fn aspect(&self) -> f32 {
        self.width_px as f32 / self.height_px.max(1) as f32
    }

    /// Display corner radius as a fraction of the screen's short side. The
    /// corner curve is concentric with the display, so scaling the ratio keeps
    /// it exact when the stage is rendered at any size.
    pub fn corner_ratio(&self) -> f32 {
        if self.point_width <= 0.0 {
            0.0
        } else {
            (self.radius_pt / self.point_width).max(0.0)
        }
    }
}

const IPHONE_FALLBACK: DeviceSpec = DeviceSpec {
    name: "iPhone",
    inches: 6.1,
    width_px: 1179,
    height_px: 2556,
    radius_pt: 55.0,
    point_width: 393.0,
    tablet: false,
};

const IPAD_FALLBACK: DeviceSpec = DeviceSpec {
    name: "iPad",
    inches: 11.0,
    width_px: 1640,
    height_px: 2360,
    radius_pt: 18.0,
    point_width: 820.0,
    tablet: true,
};

/// Spec for a ProductType string (`iPhone15,5`, `iPad17,1`, ...). Unknown
/// identifiers fall back by family until a newer model is added here.
pub fn for_product(product_type: &str) -> DeviceSpec {
    let product = product_type.trim();
    if let Some(spec) = lookup(product) {
        return spec;
    }
    if product.starts_with("iPad") {
        IPAD_FALLBACK
    } else {
        IPHONE_FALLBACK
    }
}

fn lookup(product: &str) -> Option<DeviceSpec> {
    Some(match product {
        "iPhone19,4" => DeviceSpec { name: "iPhone Duo", inches: 7.6f32, width_px: 1878, height_px: 2670, radius_pt: 79.27f32, point_width: 626f32, tablet: false },
        "iPhone19,3" => DeviceSpec { name: "iPhone 18 Pro Max", inches: 6.9f32, width_px: 1320, height_px: 2868, radius_pt: 62f32, point_width: 440f32, tablet: false },
        "iPhone19,7" => DeviceSpec { name: "iPhone 18 Pro Max", inches: 6.9f32, width_px: 1320, height_px: 2868, radius_pt: 62f32, point_width: 440f32, tablet: false },
        "iPhone19,2" => DeviceSpec { name: "iPhone 18 Pro", inches: 6.3f32, width_px: 1206, height_px: 2622, radius_pt: 62f32, point_width: 402f32, tablet: false },
        "iPhone18,5" => DeviceSpec { name: "iPhone 17e", inches: 6.1f32, width_px: 1170, height_px: 2532, radius_pt: 47.33f32, point_width: 390f32, tablet: false },
        "iPhone18,2" => DeviceSpec { name: "iPhone 17 Pro Max", inches: 6.9f32, width_px: 1320, height_px: 2868, radius_pt: 62f32, point_width: 440f32, tablet: false },
        "iPhone18,1" => DeviceSpec { name: "iPhone 17 Pro", inches: 6.3f32, width_px: 1206, height_px: 2622, radius_pt: 62f32, point_width: 402f32, tablet: false },
        "iPhone18,4" => DeviceSpec { name: "iPhone Air", inches: 6.5f32, width_px: 1260, height_px: 2736, radius_pt: 62f32, point_width: 420f32, tablet: false },
        "iPhone18,3" => DeviceSpec { name: "iPhone 17", inches: 6.3f32, width_px: 1206, height_px: 2622, radius_pt: 62f32, point_width: 402f32, tablet: false },
        "iPhone17,5" => DeviceSpec { name: "iPhone 16e", inches: 6.1f32, width_px: 1170, height_px: 2532, radius_pt: 47.33f32, point_width: 390f32, tablet: false },
        "iPhone17,2" => DeviceSpec { name: "iPhone 16 Pro Max", inches: 6.9f32, width_px: 1320, height_px: 2868, radius_pt: 62f32, point_width: 440f32, tablet: false },
        "iPhone17,1" => DeviceSpec { name: "iPhone 16 Pro", inches: 6.3f32, width_px: 1206, height_px: 2622, radius_pt: 62f32, point_width: 402f32, tablet: false },
        "iPhone17,4" => DeviceSpec { name: "iPhone 16 Plus", inches: 6.7f32, width_px: 1290, height_px: 2796, radius_pt: 55f32, point_width: 430f32, tablet: false },
        "iPhone17,3" => DeviceSpec { name: "iPhone 16", inches: 6.1f32, width_px: 1179, height_px: 2556, radius_pt: 55f32, point_width: 393f32, tablet: false },
        "iPhone16,2" => DeviceSpec { name: "iPhone 15 Pro Max", inches: 6.7f32, width_px: 1290, height_px: 2796, radius_pt: 55f32, point_width: 430f32, tablet: false },
        "iPhone16,1" => DeviceSpec { name: "iPhone 15 Pro", inches: 6.1f32, width_px: 1179, height_px: 2556, radius_pt: 55f32, point_width: 393f32, tablet: false },
        "iPhone15,5" => DeviceSpec { name: "iPhone 15 Plus", inches: 6.7f32, width_px: 1290, height_px: 2796, radius_pt: 55f32, point_width: 430f32, tablet: false },
        "iPhone15,4" => DeviceSpec { name: "iPhone 15", inches: 6.1f32, width_px: 1179, height_px: 2556, radius_pt: 55f32, point_width: 393f32, tablet: false },
        "iPhone15,3" => DeviceSpec { name: "iPhone 14 Pro Max", inches: 6.7f32, width_px: 1290, height_px: 2796, radius_pt: 55f32, point_width: 430f32, tablet: false },
        "iPhone15,2" => DeviceSpec { name: "iPhone 14 Pro", inches: 6.1f32, width_px: 1179, height_px: 2556, radius_pt: 55f32, point_width: 393f32, tablet: false },
        "iPhone14,8" => DeviceSpec { name: "iPhone 14 Plus", inches: 6.7f32, width_px: 1284, height_px: 2778, radius_pt: 53.33f32, point_width: 428f32, tablet: false },
        "iPhone14,7" => DeviceSpec { name: "iPhone 14", inches: 6.1f32, width_px: 1170, height_px: 2532, radius_pt: 47.33f32, point_width: 390f32, tablet: false },
        "iPhone14,6" => DeviceSpec { name: "iPhone SE (3rd generation)", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone14,3" => DeviceSpec { name: "iPhone 13 Pro Max", inches: 6.7f32, width_px: 1284, height_px: 2778, radius_pt: 53.33f32, point_width: 428f32, tablet: false },
        "iPhone14,2" => DeviceSpec { name: "iPhone 13 Pro", inches: 6.1f32, width_px: 1170, height_px: 2532, radius_pt: 47.33f32, point_width: 390f32, tablet: false },
        "iPhone14,5" => DeviceSpec { name: "iPhone 13", inches: 6.1f32, width_px: 1170, height_px: 2532, radius_pt: 47.33f32, point_width: 390f32, tablet: false },
        "iPhone14,4" => DeviceSpec { name: "iPhone 13 mini", inches: 5.4f32, width_px: 1080, height_px: 2340, radius_pt: 44f32, point_width: 375f32, tablet: false },
        "iPhone13,4" => DeviceSpec { name: "iPhone 12 Pro Max", inches: 6.7f32, width_px: 1284, height_px: 2778, radius_pt: 53.33f32, point_width: 428f32, tablet: false },
        "iPhone13,3" => DeviceSpec { name: "iPhone 12 Pro", inches: 6.1f32, width_px: 1170, height_px: 2532, radius_pt: 47.33f32, point_width: 390f32, tablet: false },
        "iPhone13,2" => DeviceSpec { name: "iPhone 12", inches: 6.1f32, width_px: 1170, height_px: 2532, radius_pt: 47.33f32, point_width: 390f32, tablet: false },
        "iPhone13,1" => DeviceSpec { name: "iPhone 12 mini", inches: 5.4f32, width_px: 1080, height_px: 2340, radius_pt: 44f32, point_width: 375f32, tablet: false },
        "iPhone12,8" => DeviceSpec { name: "iPhone SE (2nd generation)", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone12,5" => DeviceSpec { name: "iPhone 11 Pro Max", inches: 6.5f32, width_px: 1242, height_px: 2688, radius_pt: 39f32, point_width: 414f32, tablet: false },
        "iPhone12,3" => DeviceSpec { name: "iPhone 11 Pro", inches: 5.8f32, width_px: 1125, height_px: 2436, radius_pt: 39f32, point_width: 375f32, tablet: false },
        "iPhone12,1" => DeviceSpec { name: "iPhone 11", inches: 6.1f32, width_px: 828, height_px: 1792, radius_pt: 41.5f32, point_width: 414f32, tablet: false },
        "iPhone11,4" => DeviceSpec { name: "iPhone XS Max", inches: 6.5f32, width_px: 1242, height_px: 2688, radius_pt: 39f32, point_width: 414f32, tablet: false },
        "iPhone11,6" => DeviceSpec { name: "iPhone XS Max", inches: 6.5f32, width_px: 1242, height_px: 2688, radius_pt: 39f32, point_width: 414f32, tablet: false },
        "iPhone11,2" => DeviceSpec { name: "iPhone XS", inches: 5.8f32, width_px: 1125, height_px: 2436, radius_pt: 39f32, point_width: 375f32, tablet: false },
        "iPhone11,8" => DeviceSpec { name: "iPhone XR", inches: 6.1f32, width_px: 828, height_px: 1792, radius_pt: 41.5f32, point_width: 414f32, tablet: false },
        "iPhone10,3" => DeviceSpec { name: "iPhone X", inches: 5.8f32, width_px: 1125, height_px: 2436, radius_pt: 39f32, point_width: 375f32, tablet: false },
        "iPhone10,6" => DeviceSpec { name: "iPhone X", inches: 5.8f32, width_px: 1125, height_px: 2436, radius_pt: 39f32, point_width: 375f32, tablet: false },
        "iPhone10,2" => DeviceSpec { name: "iPhone 8 Plus", inches: 5.5f32, width_px: 1080, height_px: 1920, radius_pt: 0f32, point_width: 414f32, tablet: false },
        "iPhone10,5" => DeviceSpec { name: "iPhone 8 Plus", inches: 5.5f32, width_px: 1080, height_px: 1920, radius_pt: 0f32, point_width: 414f32, tablet: false },
        "iPhone10,1" => DeviceSpec { name: "iPhone 8", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone10,4" => DeviceSpec { name: "iPhone 8", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone9,2" => DeviceSpec { name: "iPhone 7 Plus", inches: 5.5f32, width_px: 1080, height_px: 1920, radius_pt: 0f32, point_width: 414f32, tablet: false },
        "iPhone9,4" => DeviceSpec { name: "iPhone 7 Plus", inches: 5.5f32, width_px: 1080, height_px: 1920, radius_pt: 0f32, point_width: 414f32, tablet: false },
        "iPhone9,1" => DeviceSpec { name: "iPhone 7", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone9,3" => DeviceSpec { name: "iPhone 7", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone8,4" => DeviceSpec { name: "iPhone SE (1st generation)", inches: 4f32, width_px: 640, height_px: 1136, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone8,2" => DeviceSpec { name: "iPhone 6s Plus", inches: 5.5f32, width_px: 1080, height_px: 1920, radius_pt: 0f32, point_width: 414f32, tablet: false },
        "iPhone8,1" => DeviceSpec { name: "iPhone 6s", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone7,1" => DeviceSpec { name: "iPhone 6 Plus", inches: 5.5f32, width_px: 1080, height_px: 1920, radius_pt: 0f32, point_width: 414f32, tablet: false },
        "iPhone7,2" => DeviceSpec { name: "iPhone 6", inches: 4.7f32, width_px: 750, height_px: 1334, radius_pt: 0f32, point_width: 375f32, tablet: false },
        "iPhone6,1" => DeviceSpec { name: "iPhone 5s", inches: 4f32, width_px: 640, height_px: 1136, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone6,2" => DeviceSpec { name: "iPhone 5s", inches: 4f32, width_px: 640, height_px: 1136, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone5,3" => DeviceSpec { name: "iPhone 5c", inches: 4f32, width_px: 640, height_px: 1136, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone5,4" => DeviceSpec { name: "iPhone 5c", inches: 4f32, width_px: 640, height_px: 1136, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone5,1" => DeviceSpec { name: "iPhone 5", inches: 4f32, width_px: 640, height_px: 1136, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone5,2" => DeviceSpec { name: "iPhone 5", inches: 4f32, width_px: 640, height_px: 1136, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone4,1" => DeviceSpec { name: "iPhone 4S", inches: 3.5f32, width_px: 640, height_px: 960, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone3,1" => DeviceSpec { name: "iPhone 4", inches: 3.5f32, width_px: 640, height_px: 960, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone3,2" => DeviceSpec { name: "iPhone 4", inches: 3.5f32, width_px: 640, height_px: 960, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone3,3" => DeviceSpec { name: "iPhone 4", inches: 3.5f32, width_px: 640, height_px: 960, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone2,1" => DeviceSpec { name: "iPhone 3GS", inches: 3.5f32, width_px: 320, height_px: 480, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone1,2" => DeviceSpec { name: "iPhone 3G", inches: 3.5f32, width_px: 320, height_px: 480, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPhone1,1" => DeviceSpec { name: "iPhone (1st generation)", inches: 3.5f32, width_px: 320, height_px: 480, radius_pt: 0f32, point_width: 320f32, tablet: false },
        "iPad16,10" => DeviceSpec { name: "iPad Air 13-inch (M4)", inches: 13f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad16,11" => DeviceSpec { name: "iPad Air 13-inch (M4)", inches: 13f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad16,8" => DeviceSpec { name: "iPad Air 11-inch (M4)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad16,9" => DeviceSpec { name: "iPad Air 11-inch (M4)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad17,3" => DeviceSpec { name: "iPad Pro 13-inch (M5)", inches: 13f32, width_px: 2064, height_px: 2752, radius_pt: 30f32, point_width: 1032f32, tablet: true },
        "iPad17,4" => DeviceSpec { name: "iPad Pro 13-inch (M5)", inches: 13f32, width_px: 2064, height_px: 2752, radius_pt: 30f32, point_width: 1032f32, tablet: true },
        "iPad17,1" => DeviceSpec { name: "iPad Pro 11-inch (M5)", inches: 11f32, width_px: 1668, height_px: 2420, radius_pt: 30f32, point_width: 834f32, tablet: true },
        "iPad17,2" => DeviceSpec { name: "iPad Pro 11-inch (M5)", inches: 11f32, width_px: 1668, height_px: 2420, radius_pt: 30f32, point_width: 834f32, tablet: true },
        "iPad15,7" => DeviceSpec { name: "iPad (A16)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 25f32, point_width: 820f32, tablet: true },
        "iPad15,8" => DeviceSpec { name: "iPad (A16)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 25f32, point_width: 820f32, tablet: true },
        "iPad15,5" => DeviceSpec { name: "iPad Air 13-inch (M3)", inches: 13f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad15,6" => DeviceSpec { name: "iPad Air 13-inch (M3)", inches: 13f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad15,3" => DeviceSpec { name: "iPad Air 11-inch (M3)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad15,4" => DeviceSpec { name: "iPad Air 11-inch (M3)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad16,5" => DeviceSpec { name: "iPad Pro 13-inch (M4)", inches: 13f32, width_px: 2064, height_px: 2752, radius_pt: 30f32, point_width: 1032f32, tablet: true },
        "iPad16,6" => DeviceSpec { name: "iPad Pro 13-inch (M4)", inches: 13f32, width_px: 2064, height_px: 2752, radius_pt: 30f32, point_width: 1032f32, tablet: true },
        "iPad16,3" => DeviceSpec { name: "iPad Pro 11-inch (M4)", inches: 11f32, width_px: 1668, height_px: 2420, radius_pt: 30f32, point_width: 834f32, tablet: true },
        "iPad16,4" => DeviceSpec { name: "iPad Pro 11-inch (M4)", inches: 11f32, width_px: 1668, height_px: 2420, radius_pt: 30f32, point_width: 834f32, tablet: true },
        "iPad14,10" => DeviceSpec { name: "iPad Air 13-inch (M2)", inches: 13f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad14,11" => DeviceSpec { name: "iPad Air 13-inch (M2)", inches: 13f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad14,8" => DeviceSpec { name: "iPad Air 11-inch (M2)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad14,9" => DeviceSpec { name: "iPad Air 11-inch (M2)", inches: 11f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad16,1" => DeviceSpec { name: "iPad mini (A17 Pro)", inches: 8.3f32, width_px: 1488, height_px: 2266, radius_pt: 21.5f32, point_width: 744f32, tablet: true },
        "iPad16,2" => DeviceSpec { name: "iPad mini (A17 Pro)", inches: 8.3f32, width_px: 1488, height_px: 2266, radius_pt: 21.5f32, point_width: 744f32, tablet: true },
        "iPad13,18" => DeviceSpec { name: "iPad (10th generation)", inches: 10.9f32, width_px: 1640, height_px: 2360, radius_pt: 25f32, point_width: 820f32, tablet: true },
        "iPad13,19" => DeviceSpec { name: "iPad (10th generation)", inches: 10.9f32, width_px: 1640, height_px: 2360, radius_pt: 25f32, point_width: 820f32, tablet: true },
        "iPad13,16" => DeviceSpec { name: "iPad Air (5th generation)", inches: 10.9f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad13,17" => DeviceSpec { name: "iPad Air (5th generation)", inches: 10.9f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad14,5" => DeviceSpec { name: "iPad Pro 12.9-inch (6th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad14,6" => DeviceSpec { name: "iPad Pro 12.9-inch (6th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad14,3" => DeviceSpec { name: "iPad Pro 11-inch (4th generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad14,4" => DeviceSpec { name: "iPad Pro 11-inch (4th generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad12,1" => DeviceSpec { name: "iPad (9th generation)", inches: 10.2f32, width_px: 1620, height_px: 2160, radius_pt: 0f32, point_width: 810f32, tablet: true },
        "iPad12,2" => DeviceSpec { name: "iPad (9th generation)", inches: 10.2f32, width_px: 1620, height_px: 2160, radius_pt: 0f32, point_width: 810f32, tablet: true },
        "iPad14,1" => DeviceSpec { name: "iPad mini (6th generation)", inches: 8.3f32, width_px: 1488, height_px: 2266, radius_pt: 21.5f32, point_width: 744f32, tablet: true },
        "iPad14,2" => DeviceSpec { name: "iPad mini (6th generation)", inches: 8.3f32, width_px: 1488, height_px: 2266, radius_pt: 21.5f32, point_width: 744f32, tablet: true },
        "iPad13,8" => DeviceSpec { name: "iPad Pro 12.9-inch (5th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad13,9" => DeviceSpec { name: "iPad Pro 12.9-inch (5th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad13,10" => DeviceSpec { name: "iPad Pro 12.9-inch (5th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad13,11" => DeviceSpec { name: "iPad Pro 12.9-inch (5th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad13,4" => DeviceSpec { name: "iPad Pro 11-inch (3rd generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad13,5" => DeviceSpec { name: "iPad Pro 11-inch (3rd generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad13,6" => DeviceSpec { name: "iPad Pro 11-inch (3rd generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad13,7" => DeviceSpec { name: "iPad Pro 11-inch (3rd generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad11,6" => DeviceSpec { name: "iPad (8th generation)", inches: 10.2f32, width_px: 1620, height_px: 2160, radius_pt: 0f32, point_width: 810f32, tablet: true },
        "iPad11,7" => DeviceSpec { name: "iPad (8th generation)", inches: 10.2f32, width_px: 1620, height_px: 2160, radius_pt: 0f32, point_width: 810f32, tablet: true },
        "iPad13,1" => DeviceSpec { name: "iPad Air (4th generation)", inches: 10.9f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad13,2" => DeviceSpec { name: "iPad Air (4th generation)", inches: 10.9f32, width_px: 1640, height_px: 2360, radius_pt: 18f32, point_width: 820f32, tablet: true },
        "iPad8,11" => DeviceSpec { name: "iPad Pro 12.9-inch (4th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad8,12" => DeviceSpec { name: "iPad Pro 12.9-inch (4th generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad8,9" => DeviceSpec { name: "iPad Pro 11-inch (2nd generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad8,10" => DeviceSpec { name: "iPad Pro 11-inch (2nd generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad7,11" => DeviceSpec { name: "iPad (7th generation)", inches: 10.2f32, width_px: 1620, height_px: 2160, radius_pt: 0f32, point_width: 810f32, tablet: true },
        "iPad7,12" => DeviceSpec { name: "iPad (7th generation)", inches: 10.2f32, width_px: 1620, height_px: 2160, radius_pt: 0f32, point_width: 810f32, tablet: true },
        "iPad11,3" => DeviceSpec { name: "iPad Air (3rd generation)", inches: 10.5f32, width_px: 1668, height_px: 2224, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad11,4" => DeviceSpec { name: "iPad Air (3rd generation)", inches: 10.5f32, width_px: 1668, height_px: 2224, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad11,1" => DeviceSpec { name: "iPad mini (5th generation)", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad11,2" => DeviceSpec { name: "iPad mini (5th generation)", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad8,5" => DeviceSpec { name: "iPad Pro 12.9-inch (3rd generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad8,6" => DeviceSpec { name: "iPad Pro 12.9-inch (3rd generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad8,7" => DeviceSpec { name: "iPad Pro 12.9-inch (3rd generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad8,8" => DeviceSpec { name: "iPad Pro 12.9-inch (3rd generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 18f32, point_width: 1024f32, tablet: true },
        "iPad8,1" => DeviceSpec { name: "iPad Pro 11-inch (1st generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad8,2" => DeviceSpec { name: "iPad Pro 11-inch (1st generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad8,3" => DeviceSpec { name: "iPad Pro 11-inch (1st generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad8,4" => DeviceSpec { name: "iPad Pro 11-inch (1st generation)", inches: 11f32, width_px: 1668, height_px: 2388, radius_pt: 18f32, point_width: 834f32, tablet: true },
        "iPad7,5" => DeviceSpec { name: "iPad (6th generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad7,6" => DeviceSpec { name: "iPad (6th generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad7,1" => DeviceSpec { name: "iPad Pro 12.9-inch (2nd generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 0f32, point_width: 1024f32, tablet: true },
        "iPad7,2" => DeviceSpec { name: "iPad Pro 12.9-inch (2nd generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 0f32, point_width: 1024f32, tablet: true },
        "iPad7,3" => DeviceSpec { name: "iPad Pro (10.5-inch)", inches: 10.5f32, width_px: 1668, height_px: 2224, radius_pt: 0f32, point_width: 834f32, tablet: true },
        "iPad7,4" => DeviceSpec { name: "iPad Pro (10.5-inch)", inches: 10.5f32, width_px: 1668, height_px: 2224, radius_pt: 0f32, point_width: 834f32, tablet: true },
        "iPad6,11" => DeviceSpec { name: "iPad (5th generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad6,12" => DeviceSpec { name: "iPad (5th generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad6,3" => DeviceSpec { name: "iPad Pro (9.7-inch)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad6,4" => DeviceSpec { name: "iPad Pro (9.7-inch)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad6,7" => DeviceSpec { name: "iPad Pro 12.9-inch (1st generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 0f32, point_width: 1024f32, tablet: true },
        "iPad6,8" => DeviceSpec { name: "iPad Pro 12.9-inch (1st generation)", inches: 12.9f32, width_px: 2048, height_px: 2732, radius_pt: 0f32, point_width: 1024f32, tablet: true },
        "iPad5,1" => DeviceSpec { name: "iPad mini 4", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad5,2" => DeviceSpec { name: "iPad mini 4", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad5,3" => DeviceSpec { name: "iPad Air 2", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad5,4" => DeviceSpec { name: "iPad Air 2", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,7" => DeviceSpec { name: "iPad mini 3", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,8" => DeviceSpec { name: "iPad mini 3", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,9" => DeviceSpec { name: "iPad mini 3", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,1" => DeviceSpec { name: "iPad Air", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,2" => DeviceSpec { name: "iPad Air", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,3" => DeviceSpec { name: "iPad Air", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,4" => DeviceSpec { name: "iPad mini 2", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,5" => DeviceSpec { name: "iPad mini 2", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad4,6" => DeviceSpec { name: "iPad mini 2", inches: 7.9f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad3,4" => DeviceSpec { name: "iPad (4th generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad3,5" => DeviceSpec { name: "iPad (4th generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad3,6" => DeviceSpec { name: "iPad (4th generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad2,5" => DeviceSpec { name: "iPad mini (1st generation)", inches: 7.9f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad2,6" => DeviceSpec { name: "iPad mini (1st generation)", inches: 7.9f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad2,7" => DeviceSpec { name: "iPad mini (1st generation)", inches: 7.9f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad3,1" => DeviceSpec { name: "iPad (3rd generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad3,2" => DeviceSpec { name: "iPad (3rd generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad3,3" => DeviceSpec { name: "iPad (3rd generation)", inches: 9.7f32, width_px: 1536, height_px: 2048, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad2,1" => DeviceSpec { name: "iPad 2", inches: 9.7f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad2,2" => DeviceSpec { name: "iPad 2", inches: 9.7f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad2,3" => DeviceSpec { name: "iPad 2", inches: 9.7f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad2,4" => DeviceSpec { name: "iPad 2", inches: 9.7f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        "iPad1,1" => DeviceSpec { name: "iPad (1st generation)", inches: 9.7f32, width_px: 768, height_px: 1024, radius_pt: 0f32, point_width: 768f32, tablet: true },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_models_resolve_from_product_type() {
        let plus = for_product("iPhone15,5");
        assert_eq!(plus.name, "iPhone 15 Plus");
        assert!((plus.inches - 6.7).abs() < 1e-4);
        assert_eq!((plus.width_px, plus.height_px), (1290, 2796));
        assert!((plus.corner_ratio() - 55.0 / 430.0).abs() < 1e-5);
        let ipad = for_product("iPad17,1");
        assert!(ipad.tablet);
        assert!((ipad.inches - 11.0).abs() < 1e-4);
        assert!((ipad.corner_ratio() - 30.0 / 834.0).abs() < 1e-5);
    }

    #[test]
    fn iphone_duo_and_18_pro_resolve() {
        let duo = for_product("iPhone19,4");
        assert_eq!(duo.name, "iPhone Duo");
        assert!((duo.inches - 7.6).abs() < 1e-4);
        assert_eq!((duo.width_px, duo.height_px), (1878, 2670));
        // Inner display corner radius is not published; the ratio follows
        // the measured cover display (59 pt / 466 pt).
        assert!((duo.corner_ratio() - 59.0 / 466.0).abs() < 1e-4);
        let pro = for_product("iPhone19,2");
        let pro_max = for_product("iPhone19,7");
        assert_eq!(pro.name, "iPhone 18 Pro");
        assert_eq!(pro_max.name, "iPhone 18 Pro Max");
        assert!(duo.inches > pro_max.inches && pro_max.inches > pro.inches);
    }

    #[test]
    fn sizes_span_families_and_unknown_falls_back() {
        let mini = for_product("iPhone14,4");
        let base = for_product("iPhone15,4");
        let pro_max = for_product("iPhone17,2");
        let se = for_product("iPhone12,8");
        assert!(se.inches < mini.inches && mini.inches < base.inches && base.inches < pro_max.inches);
        assert_eq!(se.corner_ratio(), 0.0);
        assert!(pro_max.corner_ratio() > base.corner_ratio());
        let unknown_phone = for_product("iPhone99,9");
        assert!(!unknown_phone.tablet);
        assert!((unknown_phone.inches - IPHONE_FALLBACK.inches).abs() < 1e-4);
        let unknown_pad = for_product("iPad99,1");
        assert!(unknown_pad.tablet);
        assert!((unknown_pad.inches - IPAD_FALLBACK.inches).abs() < 1e-4);
    }
}
