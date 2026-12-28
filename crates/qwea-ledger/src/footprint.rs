/// Estimated energy and cooling water of one request. Always an estimate, never a measurement.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Footprint {
    /// Energy in micro watt-hours.
    pub energy_uwh: u64,
    /// Cooling water in microlitres.
    pub water_ul: u64,
}
