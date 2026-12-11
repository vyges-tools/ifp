// SPDX-License-Identifier: Apache-2.0
//! Floorplan initialization — die area, site-grid snapping, and rows.
//!
//! This crate is deliberately split in two:
//!
//! - **the planner** (this module) is pure arithmetic over integers in DBU. It takes the die and
//!   core rectangles, the site dimensions and the manufacturing grid, and returns a [`Plan`]:
//!   where every row goes and what the core area becomes. No database, no I/O, no globals.
//! - **the applier** ([`apply`]) walks that plan into the database through `vyges-opendb`.
//!
//! The split is what makes the rules testable against the reference values *without* an `.odb`
//! — and the rules are where the behaviour lives. Getting the arithmetic right off-grid, at a
//! parity boundary, or on a core that snaps is the whole job; writing rows is bookkeeping.
//!
//! # Provenance
//!
//! The rules implemented here are numbered **R1**
//! …**R11** are cited on each function). That spec was extracted by reading OpenROAD's
//! `InitFloorplan.cc`, which is the **reference implementation** for this behaviour; nothing is
//! copied from it. Where a rule looks arbitrary — the lower-left snapping up while the upper
//! right does not move, or the core area being replaced by what the rows cover — it is a
//! deliberate match to observable behaviour asserted by upstream's own regression goldens.

// The crate's own name inside it: the command-line entry ([`cli_main`]) is built into the
// library too, and its `vyges_ifp::…` paths resolve here.
extern crate self as vyges_ifp;

/// An axis-aligned rectangle in database units.
/// This crate's version, as Cargo knows it — the single number the whole suite is released on.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The copyright line `--version` prints.
pub const COPYRIGHT: &str = "© 2026 Vyges. All Rights Reserved.  https://vyges.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x_min: i32,
    pub y_min: i32,
    pub x_max: i32,
    pub y_max: i32,
}

impl Rect {
    pub fn new(x_min: i32, y_min: i32, x_max: i32, y_max: i32) -> Rect {
        Rect {
            x_min,
            y_min,
            x_max,
            y_max,
        }
    }
    pub fn dx(&self) -> i32 {
        self.x_max - self.x_min
    }
    pub fn dy(&self) -> i32 {
        self.y_max - self.y_min
    }
    pub fn is_empty(&self) -> bool {
        self.dx() <= 0 || self.dy() <= 0
    }
    /// Does this rectangle fully contain `other`?
    pub fn contains(&self, other: &Rect) -> bool {
        self.x_min <= other.x_min
            && self.y_min <= other.y_min
            && self.x_max >= other.x_max
            && self.y_max >= other.y_max
    }
}

/// One entry of a hybrid site's row pattern: which site, in which orientation, and how big it
/// is. Dimensions are carried here so the planner never has to look a site up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrientedSite {
    pub site: String,
    pub orient: String,
    pub width: i32,
    pub height: i32,
}

/// A site's footprint, in DBU.
///
/// A **hybrid** site carries a `row_pattern`: a repeating sequence of other sites that tiles the
/// core in its place. Its own `height` is the height of the whole pattern, which is what makes
/// the core snap work unchanged for both kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub name: String,
    pub width: i32,
    pub height: i32,
    /// Empty for an ordinary single-height site.
    pub row_pattern: Vec<OrientedSite>,
}

impl Site {
    /// An ordinary single-height site.
    pub fn plain(name: impl Into<String>, width: i32, height: i32) -> Site {
        Site {
            name: name.into(),
            width,
            height,
            row_pattern: Vec::new(),
        }
    }
    pub fn is_hybrid(&self) -> bool {
        !self.row_pattern.is_empty()
    }
}

/// How many rows to keep (**R5**).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowParity {
    #[default]
    None,
    Even,
    Odd,
}

impl RowParity {
    pub fn parse(s: &str) -> Option<RowParity> {
        match s.to_ascii_uppercase().as_str() {
            "NONE" => Some(RowParity::None),
            "EVEN" => Some(RowParity::Even),
            "ODD" => Some(RowParity::Odd),
            _ => None,
        }
    }
}

/// One row, as it will be created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    pub site: String,
    pub x: i32,
    pub y: i32,
    /// `R0`/`MX` from the alternation of **R6**, or whatever the row pattern names (**R14**).
    pub orient: String,
    pub num_sites: i32,
    pub spacing: i32,
}

/// What the planner decided, before anything touches the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub die: Rect,
    /// The core as asked for.
    pub core_requested: Rect,
    /// The core after **R3** — lower left snapped up to the site grid.
    pub core_snapped: Rect,
    pub rows: Vec<Row>,
    /// What the rows actually cover (**R9**) — this is what the core area becomes.
    pub core_final: Rect,
    /// Rows created per site, in the order the sites were given: `(site name, count)`.
    pub rows_per_site: Vec<(String, i32)>,
    /// Set only for a hybrid floorplan: `(base site name, rows built from its pattern)`. Its
    /// presence is what distinguishes the two constructions, and the two report differently.
    pub pattern_rows: Option<(String, i32)>,
    /// **R16**'s lines (IFP-0066/67/68), in the order they were printed: after IFP-0028 and
    /// before the first IFP-0001. Empty on a hybrid floorplan, which never asks.
    pub power_offset_log: Vec<PowerOffsetLine>,
}

impl Plan {
    /// Did **R3** move the core's lower left? Determines whether IFP-28 is reported.
    pub fn core_was_snapped(&self) -> bool {
        self.core_snapped.x_min != self.core_requested.x_min
            || self.core_snapped.y_min != self.core_requested.y_min
    }
}

/// One placed instance, reduced to what the floorplan cares about: how big its master is, and
/// the two master flags that change whether "big" is a problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    pub name: String,
    /// Master width and height, in DBU.
    pub width: i32,
    pub height: i32,
    /// Pads and covers sit outside the core by definition and are exempt from the fit check.
    pub is_pad: bool,
    pub is_cover: bool,
    /// A master free to rotate 90° only has to fit the core's *larger* dimension.
    pub symmetry_r90: bool,
}

/// **R12** — the total area of every instance's master, in DBU², for the census (upstream
/// IFP-0103) and the utilization it feeds (IFP-0104).
///
/// Every instance counts, including the pads and covers the fit check skips: this is a census of
/// the design, not a question about the core. Accumulated in `f64` as upstream does, so the two
/// agree bit for bit on large designs rather than diverging by an integer rounding.
pub fn design_area(instances: &[Instance]) -> f64 {
    instances
        .iter()
        .map(|i| f64::from(i.height) * f64::from(i.width))
        .sum()
}

/// What a plan cannot be made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// A master is larger than the core area (upstream IFP-0002). Dimensions are DBU; the caller
    /// converts to microns, since only it knows the database's scale.
    InstanceDoesNotFit {
        name: String,
        width: i32,
        height: i32,
        core: Rect,
    },
    /// The die area has no extent (upstream IFP-63).
    EmptyDieArea,
    /// The die does not contain the core (upstream IFP-55).
    CoreNotInDie,
    /// A site has zero width or height — nothing can be tiled with it.
    DegenerateSite(String),
    /// An additional site's height is not a multiple of the base site's (upstream IFP-54).
    SiteHeightNotMultiple { site: String, base: String },
    /// No site produced a single row (upstream IFP-65).
    /// No row fits the core (upstream IFP-0065).
    ///
    /// ⛔ **Carries what upstream had ALREADY PRINTED when it failed.** `makeRows` warns IFP-0028
    /// if the core's lower left moved, and `makeUniformRows` warns IFP-0061 for each site that
    /// produced no rows — both BEFORE the fatal IFP-0065. Reporting only the error loses two
    /// lines the goldens assert, and `init_floorplan12` is the case that says so.
    NoRows {
        /// The core as asked for, and after the site-grid snap — IFP-0028 compares the two.
        core_requested: Rect,
        core_snapped: Rect,
        /// Sites that yielded no rows, in the order they were visited — one IFP-0061 each.
        empty_sites: Vec<String>,
        /// The power-rail phase lines (IFP-0066/67/68) `findPowerOffsetSites` printed before
        /// any row was made.
        power_offset_log: Vec<PowerOffsetLine>,
    },
    /// Row parity was asked for on a hybrid floorplan (upstream IFP-51).
    ParityWithHybridRows,
    /// A site's row pattern does not occur in the base site's (upstream IFP-48).
    IncompatibleSite { site: String, base: String },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::EmptyDieArea => write!(f, "die area is empty; cannot build rows"),
            PlanError::CoreNotInDie => write!(f, "die area must contain the core area"),
            PlanError::DegenerateSite(s) => write!(f, "site {s} has zero width or height"),
            PlanError::SiteHeightNotMultiple { site, base } => {
                write!(
                    f,
                    "site {site} height is not a multiple of site {base} height"
                )
            }
            PlanError::NoRows { .. } => write!(f, "no rows created in the core area"),
            PlanError::ParityWithHybridRows => {
                write!(
                    f,
                    "constraining row parity is not supported for hybrid rows"
                )
            }
            PlanError::IncompatibleSite { site, base } => {
                write!(f, "site {site} is incompatible with site {base}")
            }
            PlanError::InstanceDoesNotFit {
                name,
                width,
                height,
                core,
            } => write!(
                f,
                "{name} ({width}, {height} DBU) does not fit in the core area: \
                 ({}, {}) - ({}, {})",
                core.x_min, core.y_min, core.x_max, core.y_max
            ),
        }
    }
}

impl std::error::Error for PlanError {}

/// **R13** — refuse a core too small to hold one of the design's masters (upstream IFP-0002).
///
/// Three details are upstream's and all three matter:
///
/// - **pads and covers are exempt** — they belong outside the core, so their size says nothing
///   about whether the core is big enough;
/// - a master with **R90 symmetry** is free to rotate, so it only has to fit the core's *larger*
///   dimension, not width-against-width;
/// - the core checked is the one **as asked for**, before any site-grid snapping, which is why
///   the reported rectangle is the caller's own numbers.
///
/// Returns the first offender, matching upstream's stop-on-first-error.
pub fn check_instance_dimensions(instances: &[Instance], core: Rect) -> Result<(), PlanError> {
    let max_d = core.dx().max(core.dy());
    for i in instances {
        if i.is_pad || i.is_cover {
            continue;
        }
        let fails = if i.symmetry_r90 {
            i.width.max(i.height) > max_d
        } else {
            i.width > core.dx() || i.height > core.dy()
        };
        if fails {
            return Err(PlanError::InstanceDoesNotFit {
                name: i.name.clone(),
                width: i.width,
                height: i.height,
                core,
            });
        }
    }
    Ok(())
}

/// **R1** — snap a coordinate to the manufacturing grid.
///
/// Nearest, **not** floor or ceil, and a no-op when the tech declares no grid. Note this is a
/// *different* rounding from the core snap in [`snap_core_lower_left`]; the two are easy to
/// conflate and upstream uses each in exactly one place.
pub fn snap_to_mfg_grid(coord: i32, grid: Option<i32>) -> i32 {
    match grid {
        Some(g) if g > 0 => {
            let q = (coord as f64) / (g as f64);
            (q.round() as i32) * g
        }
        _ => coord,
    }
}

/// `ceil(a / b)` for positive `b`, on integers — upstream's file-static `divCeil`.
///
/// Public because the POLYGON path snaps its bounding box with the same rule, from the
/// binary rather than from `plan()`.
pub fn div_ceil(a: i32, b: i32) -> i32 {
    debug_assert!(b > 0);
    if a >= 0 {
        (a + b - 1) / b
    } else {
        -((-a) / b)
    }
}

/// **R5** — trim a row count to the requested parity.
pub fn apply_row_parity(rows_y: i32, parity: RowParity) -> i32 {
    match parity {
        RowParity::None => rows_y,
        RowParity::Even => (rows_y / 2) * 2,
        RowParity::Odd if rows_y > 0 && rows_y % 2 == 0 => rows_y - 1,
        RowParity::Odd => rows_y,
    }
}

/// **R3** — snap the core's lower left **up** to the site grid; the upper right does not move.
///
/// The asymmetry is the point, and it is not an accident of implementation: the lower left is
/// rounded up so rows start on a legal site boundary, while the upper right is left alone
/// because the row count (**R4**) is what decides where the core really ends.
///
/// Applied only when both lower-left coordinates are non-negative, matching upstream — a core
/// placed at a negative origin is left as given.
pub fn snap_core_lower_left(core: Rect, site: &Site) -> Rect {
    if core.x_min < 0 || core.y_min < 0 {
        return core;
    }
    Rect {
        x_min: div_ceil(core.x_min, site.width) * site.width,
        y_min: div_ceil(core.y_min, site.height) * site.height,
        x_max: core.x_max,
        y_max: core.y_max,
    }
}

/// A supply terminal's kind, as `dbSigType` names the two that carry a rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rail {
    Power,
    Ground,
}

impl Rail {
    /// From the signal-type string odb gives an MTerm; anything but the two supplies is `None`.
    pub fn from_sig_type(t: &str) -> Option<Rail> {
        match t {
            "POWER" => Some(Rail::Power),
            "GROUND" => Some(Rail::Ground),
            _ => None,
        }
    }
    /// `dbSigType::getString`, the word IFP-0067 prints.
    pub fn as_str(self) -> &'static str {
        match self {
            Rail::Power => "POWER",
            Rail::Ground => "GROUND",
        }
    }
    fn other(self) -> Rail {
        match self {
            Rail::Power => Rail::Ground,
            Rail::Ground => Rail::Power,
        }
    }
}

/// **R16** — the `{bottom, top}` rails of one master, from its supply-pin shapes.
///
/// `shapes` is every POWER/GROUND pin rectangle on a ROUTING layer as `(rail, y centre)`, in
/// terminal, then pin, then shape order. The bottom rail is the kind of the shape with the lowest
/// centre and the top rail the kind with the highest; a tie keeps the FIRST shape met, so the
/// iteration order is part of the rule. `None` when the master has no such shape.
pub fn infer_master_rails(shapes: &[(Rail, i32)]) -> Option<(Rail, Rail)> {
    let mut min_y = i32::MAX;
    let mut max_y = i32::MIN;
    let (mut bot, mut top) = (None, None);
    for &(rail, y) in shapes {
        if y < min_y {
            min_y = y;
            bot = Some(rail);
        }
        if y > max_y {
            max_y = y;
            top = Some(rail);
        }
    }
    Some((bot?, top?))
}

/// One CORE-class master of the library, reduced to its vote on a site's rail phase (**R16**).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreMaster {
    /// The site the master names (`SITE` in its LEF macro).
    pub site: String,
    /// The master's height, DBU. Only a master exactly one row of its site tall votes.
    pub height: i32,
    /// [`infer_master_rails`] of its supply pins.
    pub rails: Option<(Rail, Rail)>,
}

/// A line **R16** prints, in print order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerOffsetLine {
    /// IFP-0067 (warn): two single-row masters of `site` disagree; the first one's rails stand.
    Disagree { site: String, bottom: Rail },
    /// IFP-0068 (warn): an even-multiple site whose bottom and top rails differ is not offset.
    NotOffset { site: String, base: String },
    /// IFP-0066 (info): `site`'s rows start `dy` DBU (one base row) above the core.
    Offset { site: String, base: String, dy: i32 },
}

/// **R16** (OpenROAD #12344, `findPowerOffsetSites`): which sites start their rows one base-site
/// row above the core's lower edge, so that their power rails are in phase with the base rows.
///
/// The rule, paraphrased:
/// 1. Each site of the floorplan gets the rails of the first CORE master (libraries in order,
///    masters in order) that names it, is exactly one row of it tall, and has supply shapes. A
///    later voter with other rails warns IFP-0067 once per site and changes nothing.
/// 2. Row 0 of the base site has the base's bottom rail at the core's edge, or its TOP rail when
///    the base site is flipped (its row 0 is then MX). No vote for the base: no site moves.
/// 3. Sites visited in NAME order. Only a site an EVEN multiple (2, 4, ...) of the base height
///    tall is considered — an odd multiple can flip to fix its phase. Such a site with no vote
///    is skipped; one whose bottom and top rails differ cannot be fixed by a shift (IFP-0068);
///    one whose bottom rail is not row 0's is offset by one base row (IFP-0066).
pub fn find_power_offset_sites(
    base: &Site,
    sites_by_name: &[&Site],
    flipped: &[String],
    core_masters: &[CoreMaster],
) -> (Vec<String>, Vec<PowerOffsetLine>) {
    let mut log = Vec::new();
    let mut site_rails: Vec<(String, (Rail, Rail))> = Vec::new();
    let mut warned: Vec<String> = Vec::new();
    for m in core_masters {
        let Some(site) = sites_by_name.iter().find(|s| s.name == m.site) else { continue };
        if m.height != site.height {
            continue;
        }
        let Some(rails) = m.rails else { continue };
        match site_rails.iter().find(|(n, _)| n == &m.site) {
            None => site_rails.push((m.site.clone(), rails)),
            Some((_, first)) if *first != rails && !warned.contains(&m.site) => {
                warned.push(m.site.clone());
                log.push(PowerOffsetLine::Disagree { site: m.site.clone(), bottom: first.0 });
            }
            Some(_) => {}
        }
    }
    let rails_of = |name: &str| site_rails.iter().find(|(n, _)| n == name).map(|(_, r)| *r);

    let mut offset = Vec::new();
    let Some((base_bot, _)) = rails_of(&base.name) else { return (offset, log) };
    let row0_bot = if flipped.iter().any(|f| f == &base.name) { base_bot.other() } else { base_bot };
    for site in sites_by_name {
        let h = site.height;
        if site.name == base.name || h <= base.height || h % base.height != 0
            || (h / base.height) % 2 != 0
        {
            continue;
        }
        let Some((bot, top)) = rails_of(&site.name) else { continue };
        if bot != top {
            log.push(PowerOffsetLine::NotOffset { site: site.name.clone(), base: base.name.clone() });
            continue;
        }
        if bot != row0_bot {
            offset.push(site.name.clone());
            log.push(PowerOffsetLine::Offset {
                site: site.name.clone(),
                base: base.name.clone(),
                dy: base.height,
            });
        }
    }
    (offset, log)
}

/// Build the floorplan plan: **R2** → **R3** → **R4** → **R6** → **R7** → **R8** → **R9**.
///
/// `sites` is the base site followed by any additional ones; rows are generated for each, in
/// order, and row names number **globally** (R7) rather than restarting per site.
///
/// `flipped` names sites whose row-orientation phase is shifted (R6).
///
/// `instances` are checked against the core (**R13**) at exactly the point upstream checks them:
/// after the die tests, before any snapping. The order is load-bearing — a design with both an
/// empty die and an oversized macro must report the die, which is the error a caller can act on.
/// Pass `&[]` to plan geometry alone.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    die: Rect,
    core: Rect,
    sites: &[Site],
    parity: RowParity,
    flipped: &[String],
    mfg_grid: Option<i32>,
    instances: &[Instance],
) -> Result<Plan, PlanError> {
    plan_with_core_masters(die, core, sites, parity, flipped, mfg_grid, instances, &[])
}

/// [`plan`], with the library's single-row CORE masters, which decide each site's power-rail
/// phase (**R16**, [`find_power_offset_sites`]). With none given no site is offset.
#[allow(clippy::too_many_arguments)]
pub fn plan_with_core_masters(
    die: Rect,
    core: Rect,
    sites: &[Site],
    parity: RowParity,
    flipped: &[String],
    mfg_grid: Option<i32>,
    instances: &[Instance],
    core_masters: &[CoreMaster],
) -> Result<Plan, PlanError> {
    let die = Rect {
        x_min: snap_to_mfg_grid(die.x_min, mfg_grid),
        y_min: snap_to_mfg_grid(die.y_min, mfg_grid),
        x_max: snap_to_mfg_grid(die.x_max, mfg_grid),
        y_max: snap_to_mfg_grid(die.y_max, mfg_grid),
    };
    if die.is_empty() {
        return Err(PlanError::EmptyDieArea);
    }
    if !die.contains(&core) {
        return Err(PlanError::CoreNotInDie);
    }
    check_instance_dimensions(instances, core)?;
    let base = sites.first().ok_or_else(|| PlanError::NoRows {
        core_requested: core,
        core_snapped: core,
        empty_sites: Vec::new(),
        power_offset_log: Vec::new(),
    })?;
    for s in sites {
        if s.width <= 0 || s.height <= 0 {
            return Err(PlanError::DegenerateSite(s.name.clone()));
        }
    }
    // Upstream keys the sites in a std::map, so they are visited in NAME order and deduplicated
    // by name -- not in the order they were given on the command line. Both the row NUMBERING
    // and the order of the log lines follow from this, and the goldens assert both.
    let mut ordered: Vec<&Site> = sites.iter().collect();
    ordered.sort_by(|a, b| a.name.cmp(&b.name));
    ordered.dedup_by(|a, b| a.name == b.name);

    // The core snap is the SAME for both paths — a hybrid site's height is already the whole
    // pattern's height, so `divCeil` against it lands on a pattern boundary without a special
    // case. (This is why the hybrid goldens snap y to a different multiple, not a different rule.)
    let core_snapped = snap_core_lower_left(core, base);

    if base.is_hybrid() {
        // R15: parity would have to trim whole patterns, not rows, so upstream refuses (IFP-51)
        // rather than silently trimming the wrong unit.
        if parity != RowParity::None {
            return Err(PlanError::ParityWithHybridRows);
        }
        return plan_hybrid(die, core, core_snapped, &ordered, base);
    }

    // R10 applies only to the uniform path: a hybrid site's compatibility is decided by pattern
    // matching (R14), not by dividing heights, and requiring both would reject legal hybrids.
    for s in &ordered {
        if s.height % base.height != 0 {
            return Err(PlanError::SiteHeightNotMultiple {
                site: s.name.clone(),
                base: base.name.clone(),
            });
        }
    }

    // R4: the horizontal count comes from the BASE site and is shared by every row.
    let rows_x = core_snapped.dx() / base.width;
    // R16: decided once, before any row (and before the height-multiple check upstream makes
    // per site inside the row loop), so its lines precede every IFP-0001.
    let (offset_sites, power_offset_log) =
        find_power_offset_sites(base, &ordered, flipped, core_masters);

    let mut rows = Vec::new();
    let mut rows_per_site = Vec::new();
    for site in &ordered {
        let y_offset = if offset_sites.contains(&site.name) { base.height } else { 0 };
        let available_dy = (core_snapped.dy() - y_offset).max(0);
        let rows_y = apply_row_parity(available_dy / site.height, parity);
        let flip = i32::from(flipped.iter().any(|f| f == &site.name));
        for r in 0..rows_y {
            rows.push(Row {
                // R7: numbering is global, so it continues across sites.
                name: format!("ROW_{}", rows.len()),
                site: site.name.clone(),
                x: core_snapped.x_min,
                y: core_snapped.y_min + y_offset + r * site.height,
                // R6: alternate, with `flip` shifting the phase.
                orient: if (r + flip) % 2 == 0 { "R0" } else { "MX" }.to_string(),
                num_sites: rows_x,
                spacing: base.width,
            });
        }
        rows_per_site.push((site.name.clone(), rows_y));
    }
    if rows.is_empty() {
        return Err(PlanError::NoRows {
            core_requested: core,
            core_snapped,
            empty_sites: rows_per_site.iter().filter(|(_, n)| *n == 0)
                .map(|(s, _)| s.clone()).collect(),
            power_offset_log,
        });
    }

    // R9: the core area becomes what the rows cover, not what was asked for.
    let core_final = core_area_of(&rows, sites, core_snapped);

    Ok(Plan {
        die,
        core_requested: core,
        core_snapped,
        rows,
        core_final,
        rows_per_site,
        pattern_rows: None,
        power_offset_log,
    })
}

/// Mirror an orientation across X — odb's `dbOrientType::flipX`.
///
/// Used to test whether a site's pattern matches the base's *upside down*, which is how a
/// library expresses the same row sequence built from the other end.
pub fn flip_x(orient: &str) -> &'static str {
    match orient {
        "R0" => "MX",
        "MX" => "R0",
        "R180" => "MY",
        "MY" => "R180",
        "R90" => "MYR90",
        "MYR90" => "R90",
        "R270" => "MXR90",
        "MXR90" => "R270",
        _ => "R0",
    }
}

/// Does `pattern` occur in `base`, read cyclically? If so, how far up does it start?
///
/// The offset is the summed height of the base entries *before* the match, which is where rows
/// of that site have to begin so they land on the same boundaries the base pattern laid down.
fn match_pattern(base: &[OrientedSite], pattern: &[OrientedSite]) -> Option<i32> {
    let first = pattern.first()?;
    let start = base
        .iter()
        .position(|e| e.site == first.site && e.orient == first.orient)?;
    for (k, want) in pattern.iter().enumerate() {
        let got = &base[(start + k) % base.len()];
        if got.site != want.site || got.orient != want.orient {
            return None;
        }
    }
    Some(base[..start].iter().map(|e| e.height).sum())
}

/// **R14** — where `site`'s rows start inside `base`'s pattern, and in which orientation.
///
/// A site matches either as written (`R0`) or reversed with every orientation mirrored (`MX`) —
/// the same sequence built from the other end. Neither matching is upstream's IFP-48.
pub fn pattern_offset(base: &Site, site: &Site) -> Option<(i32, &'static str)> {
    if let Some(off) = match_pattern(&base.row_pattern, &site.row_pattern) {
        return Some((off, "R0"));
    }
    let flipped: Vec<OrientedSite> = site
        .row_pattern
        .iter()
        .rev()
        .map(|e| OrientedSite {
            orient: flip_x(&e.orient).to_string(),
            ..e.clone()
        })
        .collect();
    match_pattern(&base.row_pattern, &flipped).map(|off| (off, "MX"))
}

/// Build a hybrid floorplan: the base pattern tiles the core, then every hybrid site gets its
/// own rows aligned to where it appears in that pattern.
///
/// Two sets of rows are produced, and both are real: the pattern's *member* sites (IFP-0049) and
/// the hybrid sites themselves (IFP-0050), the latter spanning a whole pattern each.
fn plan_hybrid(
    die: Rect,
    core_requested: Rect,
    core: Rect,
    sites: &[&Site],
    base: &Site,
) -> Result<Plan, PlanError> {
    let pattern = &base.row_pattern;
    // Width comes from the pattern's FIRST site, not from the hybrid site itself, and every row
    // shares it — the pattern varies in height, never in width.
    let site_width = pattern[0].width;
    if site_width <= 0 {
        return Err(PlanError::DegenerateSite(pattern[0].site.clone()));
    }
    let row_width = core.dx() / site_width;

    let mut rows: Vec<Row> = Vec::new();
    let mut y = core.y_min;
    let mut r = 0usize;
    loop {
        let e = &pattern[r % pattern.len()];
        if y + e.height > core.y_max {
            break;
        }
        rows.push(Row {
            name: format!("ROW_{r}"),
            site: e.site.clone(),
            x: core.x_min,
            y,
            orient: e.orient.clone(),
            num_sites: row_width,
            spacing: site_width,
        });
        y += e.height;
        r += 1;
    }
    let pattern_rows = r as i32;

    // `sites` arrives in name order (see plan()); only the hybrid ones get their own rows,
    // because a plain member of the pattern is already covered by the loop above.
    let hybrids = sites.iter().filter(|s| s.is_hybrid());

    let mut rows_per_site = Vec::new();
    for site in hybrids {
        let (offset, orient) =
            pattern_offset(base, site).ok_or_else(|| PlanError::IncompatibleSite {
                site: site.name.clone(),
                base: base.name.clone(),
            })?;
        let mut y = core.y_min + offset;
        let mut n = 0;
        while y + site.height <= core.y_max {
            rows.push(Row {
                name: format!("ROW_{}", rows.len()),
                site: site.name.clone(),
                x: core.x_min,
                y,
                orient: orient.to_string(),
                num_sites: row_width,
                spacing: site_width,
            });
            y += site.height;
            n += 1;
        }
        rows_per_site.push((site.name.clone(), n));
    }

    if rows.is_empty() {
        return Err(PlanError::NoRows {
            core_requested,
            core_snapped: core,
            empty_sites: rows_per_site.iter().filter(|(_, n)| *n == 0)
                .map(|(s, _)| s.clone()).collect(),
            power_offset_log: Vec::new(),
        });
    }
    let core_final = Rect {
        x_min: core.x_min,
        y_min: core.y_min,
        x_max: core.x_min + row_width * site_width,
        y_max: rows.iter().map(|r| r.y).max().unwrap_or(core.y_min)
            + rows
                .iter()
                .max_by_key(|r| r.y)
                .map(|r| height_of(r, sites, pattern))
                .unwrap_or(0),
    };

    Ok(Plan {
        die,
        core_requested,
        core_snapped: core,
        rows,
        core_final,
        rows_per_site,
        pattern_rows: Some((base.name.clone(), pattern_rows)),
        power_offset_log: Vec::new(),
    })
}

/// The height of whatever site a row was built from — it may be a hybrid site or one of the
/// pattern's members, and only the two together cover every row.
fn height_of(row: &Row, sites: &[&Site], pattern: &[OrientedSite]) -> i32 {
    sites
        .iter()
        .find(|s| s.name == row.site)
        .map(|s| s.height)
        .or_else(|| {
            pattern
                .iter()
                .find(|e| e.site == row.site)
                .map(|e| e.height)
        })
        .unwrap_or(0)
}

/// **R9** — the bounding box the rows cover (`computeCoreArea` over the uniform rows).
///
/// ⚠️ Read from the ROWS, not from a per-site count stacked on the core's y_min: since **R16** a
/// site's rows may start one base row up, and its top is then one base row higher too.
fn core_area_of(rows: &[Row], sites: &[Site], snapped: Rect) -> Rect {
    let base = &sites[0];
    let rows_x = rows.first().map(|r| r.num_sites).unwrap_or(0);
    let height = |name: &str| sites.iter().find(|s| s.name == name).map(|s| s.height);
    let y_min = rows.iter().map(|r| r.y).min().unwrap_or(snapped.y_min);
    let top = rows
        .iter()
        .filter_map(|r| height(&r.site).map(|h| r.y + h))
        .max()
        .unwrap_or(snapped.y_min);
    Rect {
        x_min: snapped.x_min,
        y_min,
        x_max: snapped.x_min + rows_x * base.width,
        y_max: top,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nangate45's `FreePDK45_38x28_10R_NP_162NW_34O`: 0.19 × 1.4 µm at 2000 DBU/µm.
    fn nangate_site() -> Site {
        Site::plain("FreePDK45_38x28_10R_NP_162NW_34O", 380, 2800)
    }

    /// 🔑 THE REFERENCE CASE. Upstream's `init_floorplan1`: die 0..1000 µm, core 100..900 µm.
    /// Every number below is asserted by `init_floorplan1.ok`, so this test is the spec's
    /// worked example expressed in code — if it fails, the arithmetic is wrong, not the golden.
    #[test]
    fn the_reference_case_reproduces_every_number_in_the_golden() {
        let site = nangate_site();
        let p = plan(
            Rect::new(0, 0, 2_000_000, 2_000_000),
            Rect::new(200_000, 200_000, 1_800_000, 1_800_000),
            std::slice::from_ref(&site),
            RowParity::None,
            &[],
            None,
            &[],
        )
        .expect("plans");

        // "Core area lower left (100.000, 100.000) snapped to (100.130, 100.800)."
        assert_eq!(
            (p.core_snapped.x_min, p.core_snapped.y_min),
            (200_260, 201_600)
        );
        assert!(p.core_was_snapped(), "IFP-28 applies here");

        // "Added 570 rows of 4209 site FreePDK45_38x28_10R_NP_162NW_34O."
        assert_eq!(p.rows.len(), 570);
        assert_eq!(p.rows[0].num_sites, 4209);
        assert_eq!(p.rows_per_site, vec![(site.name.clone(), 570)]);

        // "Core BBox: ( 100.130 100.800 ) ( 899.840 898.800 )" — what the ROWS cover (R9).
        assert_eq!(
            p.core_final,
            Rect::new(200_260, 201_600, 1_799_680, 1_797_600)
        );
    }

    #[test]
    fn the_upper_right_does_not_move_when_the_lower_left_snaps() {
        // The asymmetry of R3, isolated: a from-scratch implementation that "snapped the core to
        // the site grid" symmetrically would pass the row count and fail the core bbox.
        let site = nangate_site();
        let core = Rect::new(200_000, 200_000, 1_800_000, 1_800_000);
        let s = snap_core_lower_left(core, &site);
        assert!(
            s.x_min > core.x_min && s.y_min > core.y_min,
            "lower left rounds UP"
        );
        assert_eq!(
            (s.x_max, s.y_max),
            (core.x_max, core.y_max),
            "upper right is untouched"
        );
    }

    #[test]
    fn an_already_aligned_core_is_left_alone() {
        let site = nangate_site();
        let core = Rect::new(380 * 10, 2800 * 3, 380 * 100, 2800 * 30);
        assert_eq!(snap_core_lower_left(core, &site), core);
        let p = plan(
            Rect::new(0, 0, 10_000_000, 10_000_000),
            core,
            &[site],
            RowParity::None,
            &[],
            None,
            &[],
        )
        .unwrap();
        assert!(
            !p.core_was_snapped(),
            "nothing moved, so IFP-28 must not be reported"
        );
    }

    #[test]
    fn row_parity_trims_the_count_and_never_grows_it() {
        for n in 0..8 {
            assert_eq!(apply_row_parity(n, RowParity::None), n);
            let e = apply_row_parity(n, RowParity::Even);
            assert!(e % 2 == 0 && e <= n, "even: {n} -> {e}");
            let o = apply_row_parity(n, RowParity::Odd);
            assert!(o <= n, "odd never grows: {n} -> {o}");
            if n > 0 {
                assert_eq!(o % 2, 1, "odd: {n} -> {o}");
            }
        }
        assert_eq!(
            apply_row_parity(0, RowParity::Odd),
            0,
            "0 stays 0 — there is no odd below it"
        );
    }

    #[test]
    fn orientation_alternates_and_flipping_shifts_the_phase() {
        let site = nangate_site();
        let die = Rect::new(0, 0, 10_000_000, 10_000_000);
        let core = Rect::new(0, 0, 380 * 50, 2800 * 4);
        let plain = plan(
            die,
            core,
            std::slice::from_ref(&site),
            RowParity::None,
            &[],
            None,
            &[],
        )
        .unwrap();
        assert_eq!(
            plain
                .rows
                .iter()
                .map(|r| r.orient.as_str())
                .collect::<Vec<_>>(),
            vec!["R0", "MX", "R0", "MX"]
        );
        let flipped = plan(
            die,
            core,
            std::slice::from_ref(&site),
            RowParity::None,
            std::slice::from_ref(&site.name),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(
            flipped
                .rows
                .iter()
                .map(|r| r.orient.as_str())
                .collect::<Vec<_>>(),
            vec!["MX", "R0", "MX", "R0"],
            "flipping a site shifts the phase, it does not reverse the sequence"
        );
    }

    #[test]
    fn row_names_number_globally_across_sites() {
        // R7: two sites, one numbering. Restarting per site would collide on ROW_0.
        let a = Site::plain("A", 100, 200);
        let b = Site::plain("B", 100, 400);
        let die = Rect::new(0, 0, 1_000_000, 1_000_000);
        let core = Rect::new(0, 0, 1000, 1200);
        let p = plan(die, core, &[a, b], RowParity::None, &[], None, &[]).unwrap();
        let names: Vec<&str> = p.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["ROW_0", "ROW_1", "ROW_2", "ROW_3", "ROW_4", "ROW_5", "ROW_6", "ROW_7", "ROW_8"]
        );
        assert_eq!(
            p.rows_per_site,
            vec![("A".to_string(), 6), ("B".to_string(), 3)]
        );
    }

    #[test]
    fn the_manufacturing_grid_rounds_to_nearest_not_up() {
        // R1 vs R3 — the two snaps round differently, which is exactly the pair to get wrong.
        assert_eq!(
            snap_to_mfg_grid(104, Some(10)),
            100,
            "nearest rounds down here"
        );
        assert_eq!(snap_to_mfg_grid(106, Some(10)), 110);
        assert_eq!(
            snap_to_mfg_grid(105, Some(10)),
            110,
            "halfway rounds away from zero"
        );
        assert_eq!(
            snap_to_mfg_grid(104, None),
            104,
            "no grid declared, no snap"
        );
        assert_eq!(
            snap_to_mfg_grid(104, Some(0)),
            104,
            "a zero grid is 'none', not a divide by zero"
        );
    }

    fn inst(name: &str, w: i32, h: i32) -> Instance {
        Instance {
            name: name.into(),
            width: w,
            height: h,
            is_pad: false,
            is_cover: false,
            symmetry_r90: false,
        }
    }

    /// A two-entry pattern: A upright then B mirrored, 100 + 300 DBU tall, so the pattern is 400.
    fn hybrid_pair() -> (Site, Site, Site) {
        let a = Site::plain("A", 50, 100);
        let b = Site::plain("B", 50, 300);
        let base = Site {
            name: "H".into(),
            width: 50,
            height: 400, // a hybrid site's height IS the pattern's height
            row_pattern: vec![
                OrientedSite {
                    site: "A".into(),
                    orient: "R0".into(),
                    width: 50,
                    height: 100,
                },
                OrientedSite {
                    site: "B".into(),
                    orient: "MX".into(),
                    width: 50,
                    height: 300,
                },
            ],
        };
        (base, a, b)
    }

    #[test]
    fn a_hybrid_floorplan_builds_pattern_rows_and_hybrid_rows_both() {
        // The two row sets are not alternatives: the pattern's member sites tile the core, AND
        // the hybrid site gets its own rows spanning a whole pattern each.
        let (base, ..) = hybrid_pair();
        let p = plan(
            Rect::new(0, 0, 10_000, 10_000),
            Rect::new(0, 0, 5_000, 4_000),
            std::slice::from_ref(&base),
            RowParity::None,
            &[],
            None,
            &[],
        )
        .expect("plans");

        // 4000 tall / 400 per pattern = 10 patterns = 20 member rows, and 10 hybrid rows.
        assert_eq!(p.pattern_rows, Some(("H".into(), 20)));
        assert_eq!(p.rows_per_site, vec![("H".to_string(), 10)]);
        assert_eq!(p.rows.len(), 30);

        // The member rows alternate A(100) then B(300), taking their orientation from the
        // pattern rather than from the R6 alternation.
        assert_eq!(
            (
                p.rows[0].site.as_str(),
                p.rows[0].y,
                p.rows[0].orient.as_str()
            ),
            ("A", 0, "R0")
        );
        assert_eq!(
            (
                p.rows[1].site.as_str(),
                p.rows[1].y,
                p.rows[1].orient.as_str()
            ),
            ("B", 100, "MX")
        );
        assert_eq!((p.rows[2].site.as_str(), p.rows[2].y), ("A", 400));

        // Row numbering continues across both sets — ROW_0..ROW_19 then ROW_20..
        assert_eq!(p.rows[19].name, "ROW_19");
        assert_eq!(
            (p.rows[20].name.as_str(), p.rows[20].site.as_str()),
            ("ROW_20", "H")
        );
        // Width comes from the PATTERN's first site, not the hybrid site.
        assert!(p.rows.iter().all(|r| r.num_sites == 100 && r.spacing == 50));
    }

    #[test]
    fn a_partial_pattern_at_the_top_is_not_built() {
        // The core is 500 tall: one full pattern (400) plus room for A (100) but not B (300).
        // Upstream stops mid-pattern rather than overflowing, so the last B is simply absent.
        let (base, ..) = hybrid_pair();
        let p = plan(
            Rect::new(0, 0, 10_000, 10_000),
            Rect::new(0, 0, 5_000, 500),
            std::slice::from_ref(&base),
            RowParity::None,
            &[],
            None,
            &[],
        )
        .expect("plans");
        assert_eq!(
            p.pattern_rows,
            Some(("H".into(), 3)),
            "A, B, then A again — B would overflow"
        );
        assert_eq!(
            p.rows_per_site,
            vec![("H".to_string(), 1)],
            "only one whole pattern fits"
        );
        assert_eq!(
            p.core_final.y_max, 500,
            "the last A ends exactly at the top"
        );
    }

    #[test]
    fn a_second_hybrid_site_is_offset_to_where_its_pattern_starts() {
        // H2's pattern is the SECOND half of H's, so its rows must begin 100 DBU up — at B,
        // not at the core floor. Starting both at y_min would put H2 on the wrong boundary.
        let (base, ..) = hybrid_pair();
        let h2 = Site {
            name: "H2".into(),
            width: 50,
            height: 400,
            row_pattern: vec![
                OrientedSite {
                    site: "B".into(),
                    orient: "MX".into(),
                    width: 50,
                    height: 300,
                },
                OrientedSite {
                    site: "A".into(),
                    orient: "R0".into(),
                    width: 50,
                    height: 100,
                },
            ],
        };
        assert_eq!(pattern_offset(&base, &h2), Some((100, "R0")));

        let p = plan(
            Rect::new(0, 0, 10_000, 10_000),
            Rect::new(0, 0, 5_000, 4_000),
            &[base, h2],
            RowParity::None,
            &[],
            None,
            &[],
        )
        .expect("plans");
        let h2_rows: Vec<&Row> = p.rows.iter().filter(|r| r.site == "H2").collect();
        assert_eq!(
            h2_rows[0].y, 100,
            "H2 starts where its pattern starts inside H's"
        );
        assert_eq!(
            h2_rows.len(),
            9,
            "starting 100 up, one fewer whole pattern fits below the top"
        );
    }

    #[test]
    fn a_pattern_that_matches_upside_down_is_accepted_as_mirrored() {
        // Reversed order with every orientation flipped is the same sequence read the other way,
        // so it matches — as MX. Rejecting it would refuse a legal library.
        let (base, ..) = hybrid_pair();
        let mirrored = Site {
            name: "M".into(),
            width: 50,
            height: 400,
            row_pattern: vec![
                OrientedSite {
                    site: "B".into(),
                    orient: "R0".into(),
                    width: 50,
                    height: 300,
                },
                OrientedSite {
                    site: "A".into(),
                    orient: "MX".into(),
                    width: 50,
                    height: 100,
                },
            ],
        };
        assert_eq!(pattern_offset(&base, &mirrored), Some((0, "MX")));

        // A pattern naming a site the base never mentions matches neither way.
        let alien = Site {
            name: "X".into(),
            width: 50,
            height: 100,
            row_pattern: vec![OrientedSite {
                site: "Z".into(),
                orient: "R0".into(),
                width: 50,
                height: 100,
            }],
        };
        assert_eq!(pattern_offset(&base, &alien), None);
    }

    #[test]
    fn flipping_an_orientation_is_its_own_inverse() {
        for o in ["R0", "MX", "R90", "MYR90", "R180", "MY", "R270", "MXR90"] {
            assert_eq!(flip_x(flip_x(o)), o, "flipping {o} twice must return it");
            assert_ne!(flip_x(o), o, "flipping {o} must change it");
        }
    }

    #[test]
    fn row_parity_is_refused_on_a_hybrid_floorplan() {
        // Parity would have to trim whole patterns, not rows. Upstream refuses (IFP-51) rather
        // than trimming the wrong unit, and silently ignoring the flag would be worse.
        let (base, ..) = hybrid_pair();
        for parity in [RowParity::Even, RowParity::Odd] {
            assert_eq!(
                plan(
                    Rect::new(0, 0, 10_000, 10_000),
                    Rect::new(0, 0, 5_000, 4_000),
                    std::slice::from_ref(&base),
                    parity,
                    &[],
                    None,
                    &[]
                ),
                Err(PlanError::ParityWithHybridRows)
            );
        }
    }

    #[test]
    fn a_hybrid_site_is_not_subjected_to_the_uniform_height_multiple_rule() {
        // R10 divides heights; a hybrid's compatibility is decided by pattern matching instead.
        // Applying both would reject a legal hybrid whose height is not a multiple of the base's.
        let (base, ..) = hybrid_pair();
        let odd = Site {
            name: "Odd".into(),
            width: 50,
            height: 400,
            row_pattern: base.row_pattern.clone(),
        };
        assert!(plan(
            Rect::new(0, 0, 10_000, 10_000),
            Rect::new(0, 0, 5_000, 4_000),
            &[base, odd],
            RowParity::None,
            &[],
            None,
            &[]
        )
        .is_ok());
    }

    #[test]
    fn a_master_taller_than_the_core_is_refused_and_named() {
        // The reference failure: init_floorplan10's macro is 59.09 x 65.80 um in a 60 x 60 core,
        // so it fits horizontally and not vertically. Checking only one axis would pass it.
        let core = Rect::new(20_000, 20_000, 80_000, 80_000);
        let macro_ = inst("dcache.mem", 59_090, 65_800);
        assert_eq!(
            check_instance_dimensions(&[macro_], core),
            Err(PlanError::InstanceDoesNotFit {
                name: "dcache.mem".into(),
                width: 59_090,
                height: 65_800,
                core,
            })
        );
        // Exactly the size of the core still fits: the comparison is >, not >=.
        assert!(check_instance_dimensions(&[inst("snug", 60_000, 60_000)], core).is_ok());
    }

    #[test]
    fn pads_and_covers_are_exempt_but_ordinary_masters_are_not() {
        let core = Rect::new(0, 0, 1_000, 1_000);
        let huge = inst("huge", 9_999, 9_999);
        assert!(check_instance_dimensions(std::slice::from_ref(&huge), core).is_err());
        for exempt in [
            Instance {
                is_pad: true,
                ..huge.clone()
            },
            Instance {
                is_cover: true,
                ..huge.clone()
            },
        ] {
            assert!(
                check_instance_dimensions(&[exempt], core).is_ok(),
                "a pad or cover belongs outside the core and is not measured against it"
            );
        }
    }

    #[test]
    fn an_r90_symmetric_master_only_has_to_fit_the_larger_dimension() {
        // A tall, narrow core and a wide, short master: it does not fit as drawn, but a master
        // free to rotate does fit. Comparing width-to-width would wrongly refuse it.
        let core = Rect::new(0, 0, 1_000, 5_000);
        let wide = inst("wide", 4_000, 500);
        assert!(check_instance_dimensions(std::slice::from_ref(&wide), core).is_err());
        assert!(check_instance_dimensions(
            &[Instance {
                symmetry_r90: true,
                ..wide
            }],
            core
        )
        .is_ok());
        // Rotation does not make something bigger than BOTH dimensions fit.
        assert!(check_instance_dimensions(
            &[Instance {
                symmetry_r90: true,
                ..inst("giant", 6_000, 6_000)
            }],
            core
        )
        .is_err());
    }

    #[test]
    fn the_design_area_counts_every_instance_including_the_exempt_ones() {
        // R12 is a census of the design; R13 is a question about the core. They deliberately
        // disagree about pads -- the area includes what the fit check skips.
        let insts = vec![
            inst("a", 100, 200),
            Instance {
                is_pad: true,
                ..inst("p", 300, 400)
            },
        ];
        assert_eq!(design_area(&insts), 100.0 * 200.0 + 300.0 * 400.0);
        assert_eq!(design_area(&[]), 0.0);
    }

    #[test]
    fn the_die_error_wins_over_an_oversized_macro() {
        // Upstream checks the die first. A design with both problems must report the one the
        // caller can act on, and the order is part of the contract, not an accident.
        let huge = inst("huge", 9_999_999, 9_999_999);
        assert_eq!(
            plan(
                Rect::new(0, 0, 0, 0),
                Rect::new(0, 0, 0, 0),
                &[nangate_site()],
                RowParity::None,
                &[],
                None,
                &[huge]
            ),
            Err(PlanError::EmptyDieArea)
        );
    }

    #[test]
    fn the_refusals_are_specific() {
        let site = nangate_site();
        let die = Rect::new(0, 0, 1_000_000, 1_000_000);
        assert_eq!(
            plan(
                Rect::new(0, 0, 0, 0),
                die,
                std::slice::from_ref(&site),
                RowParity::None,
                &[],
                None,
                &[]
            ),
            Err(PlanError::EmptyDieArea)
        );
        assert_eq!(
            plan(
                die,
                Rect::new(-10, -10, 2_000_000, 2_000_000),
                std::slice::from_ref(&site),
                RowParity::None,
                &[],
                None,
                &[]
            ),
            Err(PlanError::CoreNotInDie)
        );
        // A core smaller than one site tiles nothing — an error, not an empty floorplan.
        assert_eq!(
            plan(
                die,
                Rect::new(0, 0, 10, 10),
                std::slice::from_ref(&site),
                RowParity::None,
                &[],
                None,
                &[]
            ),
            Err(PlanError::NoRows {
                core_requested: Rect::new(0, 0, 10, 10),
                core_snapped: Rect::new(0, 0, 10, 10),
                // ⚠️ The site is VISITED and yields zero rows, so upstream names it in an
                // IFP-0061 before the fatal IFP-0065 — the error carries that list.
                empty_sites: vec!["FreePDK45_38x28_10R_NP_162NW_34O".to_string()],
                power_offset_log: Vec::new(),
            })
        );
        let odd = Site::plain("odd", 380, 2800 + 1);
        assert!(matches!(
            plan(
                die,
                Rect::new(0, 0, 500_000, 500_000),
                &[site, odd],
                RowParity::None,
                &[],
                None,
                &[]
            ),
            Err(PlanError::SiteHeightNotMultiple { .. })
        ));
    }
}

// ------------------------------------------------------- polygon floorplans

/// Upstream `InitFloorplan::intersectRowWithPolygon` — the horizontal spans of one row that lie
/// inside a polygon.
///
/// 🔑 **The whole rule, transcribed** (`ifp/src/InitFloorplan.cc:1238`):
///
/// ```text
/// scanline at row.yMin()                       // the row's BOTTOM edge, not its middle
/// for each edge (cyclic, p[i] -> p[(i+1) % n]):
///     skip it when y1 == y2                    // horizontal edges contribute nothing
///     crossing when (y1 <= ry && y2 > ry) || (y1 > ry && y2 <= ry)
///     x = round(x1 + (double)(x2 - x1) * (ry - y1) / (y2 - y1))
/// sort the crossings; take them in PAIRS (even-odd rule)
/// clip each pair to the row, and keep it only if it is still non-empty
/// ```
///
/// ⚠️ **The crossing test is half-open on purpose.** A vertex exactly on the scanline is counted
/// by one of its two edges and not the other, so a shape that comes to a point on the scanline
/// does not produce a doubled crossing and invert the inside/outside parity for the rest of the row.
///
/// ⚠️ **The interpolation is `double` and ROUNDS**, then narrows to `int`. Doing it in integers
/// would truncate and pull every sloped edge left by up to a DBU.
pub fn intersect_row_with_polygon(row: Rect, polygon: &[(i32, i32)]) -> Vec<Rect> {
    let row_y = row.y_min;
    let row_height = row.dy();
    let n = polygon.len();
    let mut crossings: Vec<i32> = Vec::new();

    for i in 0..n {
        let (x1, y1) = polygon[i];
        let (x2, y2) = polygon[(i + 1) % n];
        if y1 == y2 {
            continue;
        }
        let crosses = (y1 <= row_y && y2 > row_y) || (y1 > row_y && y2 <= row_y);
        if !crosses {
            continue;
        }
        let x = x1 as f64
            + (x2 - x1) as f64 * (row_y - y1) as f64 / (y2 - y1) as f64;
        crossings.push(x.round() as i32);
    }
    crossings.sort_unstable();

    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < crossings.len() {
        let (x_start, x_end) = (crossings[i], crossings[i + 1]);
        if x_end > x_start {
            let a = x_start.max(row.x_min);
            let b = x_end.min(row.x_max);
            if b > a {
                out.push(Rect { x_min: a, y_min: row_y, x_max: b, y_max: row_y + row_height });
            }
        }
        i += 2;
    }
    out
}

/// Upstream `InitFloorplan::makeUniformRowsPolygon` — one site's rows, clipped to the polygon.
///
/// 🔑 **The whole rule** (`ifp/src/InitFloorplan.cc:1298`):
///
/// ```text
/// total_rows = applyRowParity(core_bbox.dy() / site_dy, parity)   // the BBOX's height
/// for row_idx in 0..total_rows:
///     segments = intersectRowWithPolygon(bbox-wide row at y, polygon)
///     for each segment:
///         sites = segment.dx() / site_dx;  skip if 0
///         snapped_left = (segment.xMin() / site_dx) * site_dx     // integer floor
///         if snapped_left < segment.xMin():
///             snapped_left += site_dx
///             sites = (segment.dx() - (snapped_left - segment.xMin())) / site_dx
///         if sites > 0: create a row, orientation from (row_idx + flip) % 2
///     y += site_dy
/// ```
///
/// ⚠️ **The row count comes from the BOUNDING BOX**, not from the polygon — a row index exists for
/// every band of the bbox, and bands that miss the polygon simply produce no segments.
///
/// ⚠️ **The orientation alternates on `row_idx`, not on how many rows were created.** A band that
/// produced nothing still advances the phase, so a concave polygon does not flip the stripe
/// pattern of everything above it.
///
/// `first_index` is where global row numbering continues from — upstream names each row from
/// `block_->getRows().size()` at creation time.
#[allow(clippy::too_many_arguments)]
pub fn polygon_rows(
    site: &Site,
    polygon: &[(i32, i32)],
    core_bbox: Rect,
    parity: RowParity,
    flipped: bool,
    first_index: usize,
    y_offset: i32,
) -> Vec<Row> {
    let mut out = Vec::new();
    if site.width <= 0 || site.height <= 0 {
        return out;
    }
    // R16: an offset site counts its rows over what is left above the offset, and starts there.
    let available_dy = (core_bbox.dy() - y_offset).max(0);
    let total_rows = apply_row_parity(available_dy / site.height, parity);
    let flip = i32::from(flipped);
    let mut y = core_bbox.y_min + y_offset;

    for row_idx in 0..total_rows {
        let band = Rect {
            x_min: core_bbox.x_min,
            y_min: y,
            x_max: core_bbox.x_max,
            y_max: y + site.height,
        };
        for seg in intersect_row_with_polygon(band, polygon) {
            let seg_width = seg.dx();
            let seg_left = seg.x_min;
            let mut sites = seg_width / site.width;
            if sites <= 0 {
                continue;
            }
            let mut snapped_left = (seg_left / site.width) * site.width;
            if snapped_left < seg_left {
                snapped_left += site.width;
                sites = (seg_width - (snapped_left - seg_left)) / site.width;
            }
            if sites > 0 {
                out.push(Row {
                    name: format!("ROW_{}", first_index + out.len()),
                    site: site.name.clone(),
                    x: snapped_left,
                    y,
                    orient: if (row_idx + flip) % 2 == 0 { "R0" } else { "MX" }.to_string(),
                    num_sites: sites,
                    spacing: site.width,
                });
            }
        }
        y += site.height;
    }
    out
}

/// The bounding box of a polygon's vertices.
pub fn polygon_bbox(polygon: &[(i32, i32)]) -> Rect {
    Rect {
        x_min: polygon.iter().map(|p| p.0).min().unwrap_or(0),
        y_min: polygon.iter().map(|p| p.1).min().unwrap_or(0),
        x_max: polygon.iter().map(|p| p.0).max().unwrap_or(0),
        y_max: polygon.iter().map(|p| p.1).max().unwrap_or(0),
    }
}

// --------------------------------------------------------------- utilization

/// Upstream `InitFloorplan::makeDieUtilization` — derive the DIE from the placed cell area.
///
/// 🔑 **The whole rule, transcribed** (`ifp/src/InitFloorplan.cc:151`):
///
/// ```text
/// utilization /= 100
/// core_area   = designArea() / utilization
/// core_width  = std::sqrt(core_area / aspect_ratio)     // int = double expr -> TRUNCATES
/// core_height = round(core_width * aspect_ratio)        // ROUNDS, from the TRUNCATED width
/// core_lx/ly  = core_space_left / core_space_bottom
/// die         = (0, 0, core_lx + core_width + core_space_right,
///                      core_ly + core_height + core_space_top)
/// ```
///
/// ⚠️ **The width truncates and the height rounds**, and the height is computed from the
/// *already truncated* width. Writing both the same way is the natural Rust and is wrong.
///
/// ⚠️ **The die origin is always (0, 0)** — the spacings push the core inward, they do not move
/// the die.
///
/// ℹ️ This returns the die BEFORE the manufacturing-grid snap; `makeDie` applies that, and the
/// core is then re-derived from the SNAPPED die by [`core_from_die_spacing`], not from the
/// rectangle this function had in mind.
///
/// Checked by hand against `init_floorplan2`'s golden at pin `945a9f4`: design area 15.428 um²
/// at 30% and aspect 0.5 gives `core_width` 20283 and `core_height` 10142, so the die is
/// (0, 0, 24283, 14142) and snaps on Nangate45's 10-DBU grid to the golden's 12.140 x 7.070 um.
pub fn die_from_utilization(
    design_area: f64,
    utilization: f64,
    aspect_ratio: f64,
    space_bottom: i32,
    space_top: i32,
    space_left: i32,
    space_right: i32,
) -> Rect {
    let utilization = utilization / 100.0;
    let core_area = design_area / utilization;
    let core_width = (core_area / aspect_ratio).sqrt() as i32;
    let core_height = (core_width as f64 * aspect_ratio).round() as i32;
    Rect {
        x_min: 0,
        y_min: 0,
        x_max: space_left + core_width + space_right,
        y_max: space_bottom + core_height + space_top,
    }
}

/// Upstream `InitFloorplan::makeRowsWithSpacing` — the core is the die inset by the spacings.
///
/// ⚠️ **Applied to the SNAPPED die**, which is why the core can differ by a grid step from the
/// one [`die_from_utilization`] laid out.
pub fn core_from_die_spacing(
    die: Rect,
    space_bottom: i32,
    space_top: i32,
    space_left: i32,
    space_right: i32,
) -> Rect {
    Rect {
        x_min: die.x_min + space_left,
        y_min: die.y_min + space_bottom,
        x_max: die.x_max - space_right,
        y_max: die.y_max - space_top,
    }
}

// ------------------------------------------------------------ voltage domains

/// A voltage or power domain: its group name, and the bounding box of its region's boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Domain {
    pub name: String,
    pub bbox: Rect,
}

/// Upstream `odb::makeSiteLoc` (`odb/src/db/util.cpp`) — snap a coordinate to the site grid.
///
/// ```text
/// site_x  = (x - offset) / site_width          // site_width is a DOUBLE upstream
/// site_x1 = at_left_from_macro ? floor(site_x) : ceil(site_x)
/// return    site_x1 * site_width + offset      // int * double -> double, TRUNCATED on return
/// ```
///
/// ⚠️ **`at_left_from_macro` selects `floor`, not `ceil`** — the name reads as a side and behaves
/// as a direction, and `updateVoltageDomain` passes `false` for a minimum and `true` for a
/// maximum, which is how it snaps a domain box *inward*.
///
/// ⚠️ **The arithmetic is in `double` and truncates on the way back to `int`.** Doing it in
/// integers instead would round the other way for a coordinate that is already on the grid but
/// negative.
pub fn make_site_loc(x: i32, site_width: i32, at_left_from_macro: bool, offset: i32) -> i32 {
    let site_x = (x - offset) as f64 / site_width as f64;
    let site_x1 = (if at_left_from_macro { site_x.floor() } else { site_x.ceil() }) as i32;
    (site_x1 as f64 * site_width as f64 + offset as f64) as i32
}

/// Upstream `InitFloorplan::updateVoltageDomain` — rebuild the rows that cross a domain.
///
/// 🔑 **The whole rule** (`ifp/src/InitFloorplan.cc:539`), per domain group:
///
/// ```text
/// rows            = every row whose site class is NOT PAD
/// min_site_dx/dy  = the smallest site width/height among those rows
/// space           = gap, or 6 * min_site_dy when no gap was given
/// domain box      = the region's bbox, snapped INWARD to the site grid
/// for each row:
///     if row_y_max + space <= domain_y_min  or  row_y_min >= domain_y_max + space:  keep it
///     else: DESTROY it and create, in this order,
///         <row>_1        left of the domain,  if domain_x_min - space > core_lx + site_dx
///         <row>_2        right of the domain, if snapped(domain_x_max + space) + site_dx < core_ux
///         <row>_<domain> across the domain,   if the row lies wholly within its y range
/// ```
///
/// ⚠️ **`space` is named `power_domain_y_space` upstream and is used on BOTH axes** — the left and
/// right margins are the same value as the vertical one. Not a transcription slip; do not "fix" it.
///
/// ⚠️ **Only the right edge is re-snapped.** `rcr_x_min` goes through `makeSiteLoc` again;
/// `lcr_x_max` does not.
///
/// 🔑 **Destroyed rows are removed and their pieces APPENDED**, so the resulting order is every
/// surviving row in its original order followed by every piece in creation order. That is what
/// this returns, and it is why the whole set can be rebuilt in one pass instead of destroying
/// rows one at a time.
///
/// Domains are applied in sequence, each seeing the rows the previous one left, because upstream
/// re-reads `block_->getRows()` inside its group loop.
pub fn split_rows_for_domains(
    rows: Vec<Row>,
    domains: &[Domain],
    core: Rect,
    gap: Option<i32>,
    site_height: &dyn Fn(&str) -> i32,
    site_is_pad: &dyn Fn(&str) -> bool,
) -> Vec<Row> {
    let mut rows = rows;
    for d in domains {
        rows = split_rows_for_one_domain(rows, d, core, gap, site_height, site_is_pad);
    }
    rows
}

fn split_rows_for_one_domain(
    rows: Vec<Row>,
    domain: &Domain,
    core: Rect,
    gap: Option<i32>,
    site_height: &dyn Fn(&str) -> i32,
    site_is_pad: &dyn Fn(&str) -> bool,
) -> Vec<Row> {
    // Upstream builds its working list from the non-PAD rows and returns early when it is empty.
    // A PAD row is never destroyed and never inspected; it simply stays where it is.
    let considered: Vec<&Row> = rows.iter().filter(|r| !site_is_pad(&r.site)).collect();
    if considered.is_empty() {
        return rows;
    }
    let min_site_dx = considered.iter().map(|r| r.spacing).min().unwrap();
    let min_site_dy = considered.iter().map(|r| site_height(&r.site)).min().unwrap();
    if min_site_dx <= 0 || min_site_dy <= 0 {
        return rows;
    }
    let space = gap.unwrap_or(6 * min_site_dy);

    // Inward: the minimum ceils and the maximum floors.
    let dx_min = make_site_loc(domain.bbox.x_min, min_site_dx, false, 0);
    let dx_max = make_site_loc(domain.bbox.x_max, min_site_dx, true, 0);
    let dy_min = make_site_loc(domain.bbox.y_min, min_site_dy, false, 0);
    let dy_max = make_site_loc(domain.bbox.y_max, min_site_dy, true, 0);

    // 🔑 **Where a piece LANDS is decided by OpenDB, not by `ifp`.** `dbRow::destroy` frees the
    // row's table slot and the next `dbRow::create` reuses it, so a destroyed row's FIRST piece
    // takes its place in the row list and every later piece is appended. Reproduced because the
    // DEF is written in that order and the goldens assert it — ⛔ but it is a property of the
    // database, not a rule of the algorithm, so do not read intent into it.
    //
    // Measured 2026-09-01 on `init_floorplan_dbl_row`, the case that can tell the two apart:
    // `ROW_19_1`..`ROW_52_1` sit in the destroyed rows' own positions while their `_2` and
    // `_TEMP_ANALOG` pieces are appended, interleaved per row in creation order. `init_floorplan8`
    // produces no `_1` piece at all and cannot distinguish "the first piece" from "the `_2` piece".
    let mut in_place: Vec<Row> = Vec::new();
    let mut appended: Vec<Row> = Vec::new();
    for row in &rows {
        if site_is_pad(&row.site) {
            in_place.push(row.clone());
            continue;
        }
        let y_min = row.y;
        let y_max = row.y + site_height(&row.site);
        let site_dx = row.spacing;
        if y_max + space <= dy_min || y_min >= dy_max + space {
            in_place.push(row.clone());
            continue;
        }

        // Built in upstream's creation order: left, right, then the domain row.
        let mut pieces: Vec<Row> = Vec::new();
        let lcr_x_max = dx_min - space;
        if lcr_x_max > core.x_min + site_dx {
            pieces.push(Row {
                name: format!("{}_1", row.name),
                num_sites: (lcr_x_max - core.x_min) / site_dx,
                x: core.x_min,
                ..row.clone()
            });
        }

        let rcr_x_min = make_site_loc(dx_max + space, site_dx, false, 0);
        if rcr_x_min + site_dx < core.x_max {
            pieces.push(Row {
                name: format!("{}_2", row.name),
                num_sites: (core.x_max - rcr_x_min) / site_dx,
                x: rcr_x_min,
                ..row.clone()
            });
        }

        // The domain row itself, only where the row lies WHOLLY inside the domain's y range —
        // the rows in the margin above and below lose their middle and get no replacement.
        if y_min >= dy_min && y_max <= dy_max {
            pieces.push(Row {
                name: format!("{}_{}", row.name, domain.name),
                num_sites: (dx_max - dx_min) / site_dx,
                x: dx_min,
                ..row.clone()
            });
        }

        // ⬜ **A destroyed row with NO pieces leaves a HOLE**, and which later create fills it
        // depends on odb's free-list discipline. No case in the corpus reaches that — every
        // destroyed row in all three domain cases yields at least one piece — so it is left
        // unmodelled rather than guessed at. See the divergence register.
        let mut it = pieces.into_iter();
        if let Some(first) = it.next() {
            in_place.push(first);
        }
        appended.extend(it);
    }
    in_place.extend(appended);
    in_place
}

#[cfg(test)]
mod polygon_tests {
    use super::*;

    /// An L, counter-clockwise: wide at the bottom, narrow on the left above the notch.
    fn ell() -> Vec<(i32, i32)> {
        vec![(0, 0), (1000, 0), (1000, 400), (400, 400), (400, 1000), (0, 1000)]
    }

    #[test]
    fn a_scanline_below_the_notch_spans_the_whole_shape() {
        let row = Rect { x_min: 0, y_min: 0, x_max: 1000, y_max: 100 };
        assert_eq!(
            intersect_row_with_polygon(row, &ell()),
            vec![Rect { x_min: 0, y_min: 0, x_max: 1000, y_max: 100 }]
        );
    }

    #[test]
    fn a_scanline_above_the_notch_stops_at_the_step() {
        let row = Rect { x_min: 0, y_min: 600, x_max: 1000, y_max: 700 };
        assert_eq!(
            intersect_row_with_polygon(row, &ell()),
            vec![Rect { x_min: 0, y_min: 600, x_max: 400, y_max: 700 }],
            "above the notch the shape is only 400 wide"
        );
    }

    /// ⚠️ The band is clipped to the ROW, so a polygon wider than the band still yields the band.
    #[test]
    fn segments_are_clipped_to_the_row_they_came_from() {
        let row = Rect { x_min: 200, y_min: 0, x_max: 600, y_max: 100 };
        assert_eq!(
            intersect_row_with_polygon(row, &ell()),
            vec![Rect { x_min: 200, y_min: 0, x_max: 600, y_max: 100 }]
        );
    }

    /// ⛔ A shape that comes to a point ON the scanline must not double-count the vertex. The
    /// half-open crossing test is what prevents the parity inverting for the rest of the row.
    #[test]
    fn a_vertex_exactly_on_the_scanline_is_counted_once() {
        // A diamond whose left and right corners sit at y = 500.
        let diamond = vec![(500, 0), (1000, 500), (500, 1000), (0, 500)];
        let row = Rect { x_min: 0, y_min: 500, x_max: 1000, y_max: 600 };
        let got = intersect_row_with_polygon(row, &diamond);
        assert_eq!(got.len(), 1, "one span, not two or zero: {got:?}");
        assert_eq!((got[0].x_min, got[0].x_max), (0, 1000));
    }

    /// ⚠️ A sloped edge interpolates in `double` and ROUNDS.
    #[test]
    fn a_sloped_edge_rounds_rather_than_truncating() {
        // Edge from (0,0) to (3,10): at y = 1 the exact x is 0.3 -> 0; at y = 5 it is 1.5 -> 2.
        let tri = vec![(0, 0), (3, 10), (1000, 10), (1000, 0)];
        let at = |y| intersect_row_with_polygon(
            Rect { x_min: -10, y_min: y, x_max: 1000, y_max: y + 1 }, &tri)[0].x_min;
        assert_eq!(at(1), 0, "0.3 rounds to 0");
        assert_eq!(at(5), 2, "1.5 rounds AWAY from zero to 2, it does not truncate to 1");
    }

    /// The row count comes from the bounding box, and a band that misses the shape makes nothing —
    /// but it still advances the orientation phase.
    #[test]
    fn bands_that_miss_the_polygon_still_advance_the_orientation() {
        // Two separate blocks stacked with a gap: y 0..200 and y 400..600, 1000 wide.
        let two = vec![(0, 0), (1000, 0), (1000, 200), (0, 200)];
        let site = Site::plain("s", 100, 200);
        let bbox = Rect { x_min: 0, y_min: 0, x_max: 1000, y_max: 600 };
        let rows = polygon_rows(&site, &two, bbox, RowParity::None, false, 0, 0);
        assert_eq!(rows.len(), 1, "only the band inside the shape makes a row");
        assert_eq!(rows[0].orient, "R0");
        assert_eq!(rows[0].num_sites, 10);
        assert_eq!(rows[0].name, "ROW_0", "numbering starts where it was told to");
    }

    /// The left edge of a segment is snapped UP to the site grid, and the site count follows the
    /// shift rather than the original width.
    #[test]
    fn a_segment_starting_off_grid_is_snapped_up_and_loses_the_partial_site() {
        // A shape starting at x = 150 on a 100-wide site: the row starts at 200, not 150.
        let shape = vec![(150, 0), (1000, 0), (1000, 200), (150, 200)];
        let site = Site::plain("s", 100, 200);
        let bbox = Rect { x_min: 150, y_min: 0, x_max: 1000, y_max: 200 };
        let rows = polygon_rows(&site, &shape, bbox, RowParity::None, false, 0, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].x, 200, "snapped up from 150");
        // width 850, shifted by 50 -> 800 / 100 = 8
        assert_eq!(rows[0].num_sites, 8);
    }
}

#[cfg(test)]
mod utilization_tests {
    use super::*;

    /// ⛔ The width TRUNCATES and the height ROUNDS, from the already-truncated width.
    ///
    /// Numbers are `init_floorplan2`'s, worked from its golden: 15.428 um² at 2000 DBU/um is
    /// 61,712,000 DBU², 30% utilization and aspect 0.5.
    #[test]
    fn the_die_follows_upstreams_truncate_then_round() {
        let die = die_from_utilization(61_712_000.0, 30.0, 0.5, 2000, 2000, 2000, 2000);
        // core_area = 205706666.7; sqrt(core_area/0.5) = 20283.32 -> 20283 (TRUNCATED)
        // round(20283 * 0.5) = round(10141.5) = 10142 (ROUNDED AWAY FROM ZERO)
        assert_eq!(die, Rect { x_min: 0, y_min: 0, x_max: 24283, y_max: 14142 });
        // On Nangate45's 10-DBU manufacturing grid this is the golden's 12.140 x 7.070 um.
        assert_eq!(snap_to_mfg_grid(die.x_max, Some(10)), 24280);
        assert_eq!(snap_to_mfg_grid(die.y_max, Some(10)), 14140);
    }

    /// The two roundings are genuinely different — a witness chosen so they disagree, since the
    /// corpus's own cases wash the difference out in the grid snap.
    #[test]
    fn truncating_the_height_too_would_give_a_different_die() {
        // aspect 0.5 and an odd core_width make `core_width * aspect` land exactly on .5.
        let die = die_from_utilization(61_712_000.0, 30.0, 0.5, 0, 0, 0, 0);
        assert_eq!(die.x_max, 20283, "width truncates");
        assert_eq!(die.y_max, 10142, "height rounds UP from 10141.5, it does not truncate to 10141");
    }

    /// ⚠️ The die origin is always (0, 0); the spacings push the core in, not the die out.
    #[test]
    fn the_spacings_extend_the_die_but_never_move_its_origin() {
        let die = die_from_utilization(61_712_000.0, 30.0, 0.5, 100, 200, 300, 400);
        assert_eq!((die.x_min, die.y_min), (0, 0));
        assert_eq!(die.x_max, 300 + 20283 + 400);
        assert_eq!(die.y_max, 100 + 10142 + 200);
    }

    /// The core comes back off the die, so a snapped die gives a shifted core — upstream's own
    /// two-step, and the reason the core is not simply what the die computation assumed.
    #[test]
    fn the_core_is_re_derived_from_the_snapped_die() {
        let snapped = Rect { x_min: 0, y_min: 0, x_max: 24280, y_max: 14140 };
        let core = core_from_die_spacing(snapped, 2000, 2000, 2000, 2000);
        assert_eq!(core, Rect { x_min: 2000, y_min: 2000, x_max: 22280, y_max: 12140 });
    }

    /// ⚠️ Every instance counts, pads and covers included.
    #[test]
    fn the_design_area_counts_pads_and_covers_too() {
        let inst = |w, h, pad, cover| Instance {
            name: "i".into(),
            width: w,
            height: h,
            is_pad: pad,
            is_cover: cover,
            symmetry_r90: false,
        };
        let a = design_area(&[inst(10, 20, false, false), inst(30, 40, true, false),
                              inst(50, 60, false, true)]);
        assert_eq!(a, 200.0 + 1200.0 + 3000.0);
    }
}

#[cfg(test)]
mod voltage_domain_tests {
    use super::*;

    fn row(name: &str, y: i32, site: &str) -> Row {
        Row {
            name: name.into(),
            site: site.into(),
            x: 0,
            y,
            orient: "N".into(),
            num_sites: 100,
            spacing: 10,
        }
    }

    /// ⚠️ `at_left_from_macro` is `floor`, and the arithmetic goes through `double`.
    #[test]
    fn make_site_loc_floors_for_a_maximum_and_ceils_for_a_minimum() {
        // 27 on a 10-wide grid: inward from below is 30, inward from above is 20.
        assert_eq!(make_site_loc(27, 10, false, 0), 30, "ceil");
        assert_eq!(make_site_loc(27, 10, true, 0), 20, "floor");
        // Already on the grid: neither moves it.
        assert_eq!(make_site_loc(30, 10, false, 0), 30);
        assert_eq!(make_site_loc(30, 10, true, 0), 30);
        // The offset is subtracted before and added back after.
        assert_eq!(make_site_loc(27, 10, true, 5), 25);
    }

    /// ⛔ A row clear of the domain and its margin is untouched; a row crossing it is REPLACED by
    /// its pieces, and the pieces are appended after every survivor.
    #[test]
    fn a_row_crossing_a_domain_is_replaced_and_the_first_piece_takes_its_place() {
        let h = |_: &str| 10;
        let pad = |_: &str| false;
        // Core 0..1000 x 0..1000, domain 300..600 in both axes, gap 0 so the margin is exactly
        // the domain box and only the crossing rows move.
        let d = Domain {
            name: "PD".into(),
            bbox: Rect { x_min: 300, y_min: 300, x_max: 600, y_max: 600 },
        };
        let core = Rect { x_min: 0, y_min: 0, x_max: 1000, y_max: 1000 };
        let rows = vec![row("ROW_0", 0, "s"), row("ROW_1", 400, "s"), row("ROW_2", 900, "s")];

        let out = split_rows_for_domains(rows, &[d], core, Some(0), &h, &pad);
        let names: Vec<&str> = out.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["ROW_0", "ROW_1_1", "ROW_2", "ROW_1_2", "ROW_1_PD"],
            "the FIRST piece takes the destroyed row's place; the rest are appended"
        );

        let left = out.iter().find(|r| r.name == "ROW_1_1").unwrap();
        assert_eq!((left.x, left.num_sites), (0, 30), "core_lx .. domain_x_min - gap");
        let right = out.iter().find(|r| r.name == "ROW_1_2").unwrap();
        assert_eq!((right.x, right.num_sites), (600, 40), "domain_x_max .. core_ux");
        let mid = out.iter().find(|r| r.name == "ROW_1_PD").unwrap();
        assert_eq!((mid.x, mid.num_sites), (300, 30), "across the domain itself");
    }

    /// ⛔ **The default margin is 6x the minimum site height, not zero** — so rows well clear of
    /// the domain box are still rebuilt.
    #[test]
    fn the_default_margin_is_six_minimum_site_heights() {
        let h = |_: &str| 10;
        let pad = |_: &str| false;
        let d = Domain {
            name: "PD".into(),
            bbox: Rect { x_min: 300, y_min: 300, x_max: 600, y_max: 600 },
        };
        let core = Rect { x_min: 0, y_min: 0, x_max: 1000, y_max: 1000 };
        // The margin is 6 * 10 = 60, and the keep test is `y_max + space <= domain_y_min`.
        //
        // y=230 -> y_max 240, and 240 + 60 == 300 exactly, so the row is KEPT. The comparison is
        // `<=`, and a row touching the margin edge survives.
        let kept = split_rows_for_domains(vec![row("R", 230, "s")], std::slice::from_ref(&d), core, None, &h, &pad);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "R", "exactly on the margin edge, so untouched");

        // y=240 -> 250 + 60 > 300, one site height further in, and now it is rebuilt.
        let out = split_rows_for_domains(vec![row("R", 240, "s")], &[d], core, None, &h, &pad);
        assert!(out.iter().all(|r| r.name != "R"), "the row itself is gone");
        let names: Vec<&str> = out.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["R_1", "R_2"], "_1 in place, _2 appended");
        // ⚠️ It sits in the MARGIN, below the domain's own y range, so it gets NO domain row --
        // the middle is simply lost.
        assert!(out.iter().all(|r| r.name != "R_PD"), "margin rows lose their middle entirely");
    }

    /// A PAD row is never inspected and never destroyed — upstream leaves it out of the working
    /// list altogether.
    #[test]
    fn pad_rows_are_left_alone() {
        let h = |_: &str| 10;
        let d = Domain {
            name: "PD".into(),
            bbox: Rect { x_min: 300, y_min: 300, x_max: 600, y_max: 600 },
        };
        let core = Rect { x_min: 0, y_min: 0, x_max: 1000, y_max: 1000 };
        let out = split_rows_for_domains(
            vec![row("PADROW", 400, "padsite")],
            &[d],
            core,
            Some(0),
            &h,
            &|s| s == "padsite",
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "PADROW", "a PAD row crossing the domain still survives");
    }
}

// ---------------------------------------------------------------- make_tracks

/// One layer's track pattern on one axis, exactly as `dbTrackGrid::addGridPattern*` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackPattern {
    pub origin: i32,
    pub count: i32,
    pub step: i32,
}

/// Upstream `InitFloorplan::makeTracks(layer, x_offset, x_pitch, y_offset, y_pitch)`, one axis.
///
/// 🔑 **The whole rule, transcribed** (`ifp/src/InitFloorplan.cc:1032`):
///
/// ```text
/// if offset == 0        -> offset = pitch          // a zero offset means "one pitch in"
/// if offset > die span  -> SKIP the layer entirely (IFP-21 / IFP-22)
/// count  = (die_span - offset) / pitch + 1         // INTEGER division
/// origin = die_min + offset
/// if origin - min_width/2 < die_min  -> origin += pitch; count--   // first track unroutable
/// last   = origin + (count - 1) * pitch
/// if last + min_width/2 > die_max    -> count--                    // last track unroutable
/// ```
///
/// ⚠️ **`min_width / 2` is INTEGER division**, and both guards use it. An odd `min_width` therefore
/// rounds toward zero — writing this as a float halves a DBU and moves the first track on any layer
/// whose min width is odd.
///
/// ⚠️ **The two guards are SEQUENTIAL, not alternatives.** The last-track check reads the origin the
/// first-track check may already have moved, so a pattern can lose a track at each end.
///
/// Returns `None` when upstream skips the layer, which is a WARNING there and must not be
/// silently turned into an empty pattern — an empty grid compares equal to every other empty grid.
pub fn track_pattern(
    die_min: i32,
    die_span: i32,
    offset: i32,
    pitch: i32,
    min_width: i32,
) -> Option<TrackPattern> {
    let offset = if offset == 0 { pitch } else { offset };
    if offset > die_span {
        return None;
    }
    let mut count = (die_span - offset) / pitch + 1;
    let mut origin = die_min + offset;
    if origin - min_width / 2 < die_min {
        origin += pitch;
        count -= 1;
    }
    let last = origin + (count - 1) * pitch;
    if last + min_width / 2 > die_min + die_span {
        count -= 1;
    }
    Some(TrackPattern { origin, count, step: pitch })
}

/// Which axis' offset overflowed the die. Upstream returns on the FIRST one, so only one is ever
/// reported even when both are out of range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackSkip {
    /// `x_offset > die width` — IFP-21.
    X,
    /// `y_offset > die height` — IFP-22.
    Y,
}

/// Upstream `InitFloorplan::makeTracks(layer, ...)` — the WHOLE function, both axes together.
///
/// ⛔ **The skip is the whole LAYER, not one axis.** Upstream tests `x_offset`, then `y_offset`,
/// and `return`s from `makeTracks` on either — and the `return` sits *above* `findTrackGrid`, so
/// neither `addGridPatternX` nor `addGridPatternY` runs. An out-of-range **y** offset therefore
/// suppresses the **x** pattern too, even though x passed its own test.
///
/// 🔑 **This is why the axes cannot be planned independently.** Calling [`track_pattern`] once per
/// axis and skipping only the failing one is a faithful transcription of the body placed in the
/// wrong call structure — every warning is still correct, so no log comparison can see it.
///
/// Measured 2026-09-01 at pin `945a9f4` on upstream's own `make_tracks4`, the case written for
/// this rule: the reference writes **zero** TRACKS for its two calls; the per-axis form wrote
/// **two** patterns (a Y for the call whose x overflowed, an X for the call whose y overflowed),
/// each with the reference's own numbers. The control — the same layer with both offsets in
/// range — agrees exactly on both sides, which is what makes the difference attributable.
#[allow(clippy::too_many_arguments)] // the reference's own argument list
pub fn track_patterns(
    die_x: i32,
    dx: i32,
    die_y: i32,
    dy: i32,
    x_offset: i32,
    x_pitch: i32,
    y_offset: i32,
    y_pitch: i32,
    min_width: i32,
) -> Result<(TrackPattern, TrackPattern), TrackSkip> {
    // `?` reproduces the early return: X is tested first, and a failure on either axis leaves the
    // caller with nothing to add.
    let px = track_pattern(die_x, dx, x_offset, x_pitch, min_width).ok_or(TrackSkip::X)?;
    let py = track_pattern(die_y, dy, y_offset, y_pitch, min_width).ok_or(TrackSkip::Y)?;
    Ok((px, py))
}

/// Upstream `InitFloorplan::makeTracksNonUniform` — the SEQUENCE of ordinary `makeTracks` calls a
/// layer carrying `LEF58_PITCH` (`FIRSTLASTPITCH`) expands into. Returns each call's `y_offset`.
///
/// 🔑 **The whole rule, transcribed** (`ifp/src/InitFloorplan.cc:1122`):
///
/// ```text
/// cell_row_height = the height of the FIRST row whose site class is CORE    // IFP-45 if none
/// y_track_count   = (cell_row_height - 2*first_last_pitch) / y_pitch + 1
/// origin_y        = die_y_min + first_last_pitch
/// repeat y_track_count times:
///     makeTracks(layer, x_offset, x_pitch, origin_y, cell_row_height)
///     origin_y += y_pitch
/// origin_y += first_last_pitch - y_pitch
/// makeTracks(layer, x_offset, x_pitch, origin_y, cell_row_height)           // one MORE, always
/// ```
///
/// ⚠️ **Every call passes `cell_row_height` as the y PITCH**, not `y_pitch`. The row height is what
/// the pattern repeats on; `y_pitch` only spaces the origins *within* one row. Reading `y_pitch` as
/// the pattern step produces one grid at the wrong spacing instead of a stack of them.
///
/// ⚠️ **The layer's own `y_offset` is passed to the reference and never read.** Its body derives
/// every origin from `first_last_pitch`, so the parameter is dead — do not "restore" it.
///
/// ⚠️ **The final call is unconditional**, so the layer gets `y_track_count + 1` patterns on each
/// axis, and the x pattern is therefore added **identically that many times**. `y_track_count` can
/// be zero or negative when `first_last_pitch` is large, leaving only that final call. Reproduced
/// without a guard, because upstream has none.
///
/// Measured 2026-09-01 on ASAP7 (`make_tracks7`): `cell_row_height` 270, `y_pitch` 36,
/// `first_last_pitch` 45 gives origins **45, 81, 117, 153, 189, 225, 270** — the reference's own
/// seven `TRACKS Y … STEP 270` lines, the last with one fewer track because it starts higher.
pub fn non_uniform_track_origins(
    die_y_min: i32,
    cell_row_height: i32,
    y_pitch: i32,
    first_last_pitch: i32,
) -> Vec<i32> {
    let y_track_count = (cell_row_height - 2 * first_last_pitch) / y_pitch + 1;
    let mut origin_y = die_y_min + first_last_pitch;
    let mut out = Vec::new();
    for _ in 0..y_track_count {
        out.push(origin_y);
        origin_y += y_pitch;
    }
    origin_y += first_last_pitch - y_pitch;
    out.push(origin_y);
    out
}

/// Upstream `ifp::microns_to_mfg_grid` (`InitFloorplan.tcl:295`).
///
/// 🔑 **Double rounding, and it is not decoration**: `round(round(um * dbu / grid) * grid)`. The
/// inner round picks the nearest whole manufacturing-grid step; the outer one lands it on a DBU.
/// Collapsing this to `round(um * dbu)` puts an off-grid track origin into the database.
pub fn microns_to_mfg_grid(microns: f64, dbu_per_micron: i32, manufacturing_grid: i32) -> i32 {
    if manufacturing_grid > 0 {
        let g = manufacturing_grid as f64;
        ((microns * dbu_per_micron as f64 / g).round() * g).round() as i32
    } else {
        (microns * dbu_per_micron as f64).round() as i32
    }
}

/// A `--track-mask` request: the DEF `TRACKS ... MASK <first> [SAMEMASK]` for one layer's tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackMask {
    pub layer: String,
    /// The mask of the first track, 1..=3; the masks then cycle track by track.
    pub first_mask: u8,
    /// Every track on `first_mask` (DEF `SAMEMASK`).
    pub same_mask: bool,
}

/// Parse `LAYER:FIRST[:SAMEMASK]` (FIRST 1..=3). Not a reference ifp option — the reference's
/// `make_tracks` writes no track masks; this one exists so a multi-patterned layer's tracks carry
/// the colour grid its wires are coloured by (DEF `TRACKS ... MASK`).
pub fn parse_track_mask(spec: &str) -> Result<TrackMask, String> {
    let f: Vec<&str> = spec.split(':').collect();
    let usage = || format!("--track-mask wants LAYER:FIRST[:SAMEMASK], got {spec:?}");
    if f.len() < 2 || f.len() > 3 || f[0].is_empty() {
        return Err(usage());
    }
    let first_mask = match f[1].trim().parse::<u8>() {
        Ok(m @ 1..=3) => m,
        _ => return Err(format!("--track-mask {spec:?}: the first mask must be 1, 2 or 3")),
    };
    let same_mask = match f.get(2).map(|t| t.trim().to_ascii_uppercase()) {
        None => false,
        Some(t) if t == "SAMEMASK" => true,
        Some(_) => return Err(usage()),
    };
    Ok(TrackMask { layer: f[0].to_string(), first_mask, same_mask })
}

/// Why a `--track-mask` cannot apply to a layer: it must be a routing layer with more masks than
/// one, and the first mask must be one of them. `None` when it applies.
pub fn track_mask_refusal(m: &TrackMask, layer_type: &str, num_masks: u32) -> Option<String> {
    if layer_type != "ROUTING" {
        return Some(format!("--track-mask: {} is not a routing layer ({layer_type})", m.layer));
    }
    if num_masks < 2 {
        return Some(format!("--track-mask: {} is a single-mask layer (no MASK in the LEF)", m.layer));
    }
    if m.first_mask as u32 > num_masks {
        return Some(format!(
            "--track-mask: {} has {num_masks} masks, so the first mask cannot be {}",
            m.layer, m.first_mask
        ));
    }
    None
}

/// The DEF track mask of each preferred-direction pattern of one layer, so that the layer's
/// tracks, all patterns together in coordinate order, take `first_mask` and then cycle through
/// the masks (or all stay on it with `same_mask`).
///
/// One pattern: the request as given. Several (the non-uniform grid `make_tracks` lays for a
/// first/last-pitch layer: one pattern per track of a row, each stepping a row height, or several
/// `--track` entries for one layer): a DEF mask belongs to one pattern and cycles along THAT
/// pattern only, so one first mask on every pattern would give all the tracks of a row the same
/// mask. Each pattern instead gets the mask its first track takes in the layer-wide cycle, with
/// SAMEMASK when every track of the pattern takes the same one. A pattern whose tracks follow
/// neither DEF form is refused with the reason: DEF cannot say it, and no mask is invented.
pub fn plan_track_masks(
    patterns: &[TrackPattern],
    first_mask: u8,
    same_mask: bool,
    num_masks: u32,
) -> Result<Vec<(u8, bool)>, String> {
    if same_mask || patterns.len() < 2 {
        return Ok(vec![(first_mask, same_mask); patterns.len()]);
    }
    let lines = |p: TrackPattern| (0..p.count.max(0)).map(move |k| p.origin as i64 + k as i64 * p.step as i64);
    let mut order: Vec<i64> = patterns.iter().copied().flat_map(lines).collect();
    order.sort_unstable();
    order.dedup();
    let n = num_masks.max(1) as i64;
    let mask_at = |c: i64| -> u8 {
        let rank = order.binary_search(&c).expect("every line is in the order") as i64;
        ((first_mask as i64 - 1 + rank) % n) as u8 + 1
    };
    let mut out = Vec::with_capacity(patterns.len());
    for (k, p) in patterns.iter().enumerate() {
        let masks: Vec<u8> = lines(*p).map(mask_at).collect();
        let Some(&first) = masks.first() else {
            out.push((first_mask, false));
            continue;
        };
        if masks.len() > 1 && masks.iter().all(|&m| m == first) {
            out.push((first, true));
        } else if masks.iter().enumerate().all(|(j, &m)| m as i64 == (first as i64 - 1 + j as i64) % n + 1) {
            out.push((first, false));
        } else {
            return Err(format!(
                "--track-mask: pattern {k} (origin {}, step {}) cannot carry the layer's mask cycle: \
                 a DEF track mask either cycles along one pattern or stays on one mask",
                p.origin, p.step
            ));
        }
    }
    Ok(out)
}

/// The mask to pass with each `add_track_pattern_*_masked` call of one layer, in call order
/// (X then Y per pattern pair, `makeTracks`'s order), so that reading the grid back gives every
/// pattern `planned[i]` on both axes.
///
/// 🔑 odb rule (`dbTrackGrid`, pinned revision): one (first mask, samemask) list serves the X and
/// Y patterns together, appended per call, and pattern `i` of EITHER axis reads entry `i`. So with
/// calls X0, Y0, X1, Y1 …, entry `i` comes from call `i`, not from pattern `i`'s own call: call
/// `c` passes `planned[c]`, and calls past the planned count pass their own pattern's mask
/// (entries no read reaches). Valid only on a grid that held no patterns before these calls.
pub fn mask_per_call(planned: &[(u8, bool)]) -> Vec<(u8, bool)> {
    (0..planned.len() * 2).map(|c| planned.get(c).copied().unwrap_or(planned[c / 2])).collect()
}

#[cfg(test)]
mod track_mask_tests {
    use super::*;

    fn pat(origin: i32, count: i32, step: i32) -> TrackPattern {
        TrackPattern { origin, count, step }
    }

    /// The DEF reading of a pattern's mask: the first track's, then cycling (or held, SAMEMASK).
    fn def_masks(p: &TrackPattern, (first, same): (u8, bool), n: i64) -> Vec<(i64, u8)> {
        (0..p.count as i64)
            .map(|k| {
                let m = if same { first } else { ((first as i64 - 1 + k) % n) as u8 + 1 };
                (p.origin as i64 + k * p.step as i64, m)
            })
            .collect()
    }

    /// Every planned grid, read back by the DEF rule, alternates in coordinate order from the
    /// requested first mask. Eight tracks per row (an even count): each pattern holds one mask.
    #[test]
    fn a_non_uniform_grid_alternates_across_patterns_not_along_each() {
        // A row of 360 with tracks at 30 + 50k (k < 7) and the row-boundary track at 360.
        let mut pats: Vec<TrackPattern> = (0..7).map(|k| pat(30 + 50 * k, 4, 360)).collect();
        pats.push(pat(360, 4, 360));
        let plan = plan_track_masks(&pats, 2, false, 2).unwrap();
        assert!(plan.iter().all(|&(_, same)| same), "{plan:?}");
        let mut all: Vec<(i64, u8)> = pats.iter().zip(&plan).flat_map(|(p, &m)| def_masks(p, m, 2)).collect();
        all.sort_unstable();
        assert_eq!(all[0].1, 2);
        assert!(all.windows(2).all(|w| w[0].1 != w[1].1), "{all:?}");
    }

    /// Seven tracks per row (odd): the layer-wide cycle runs along each pattern, so each pattern
    /// cycles from its own first mask.
    #[test]
    fn an_odd_track_count_per_row_cycles_along_each_pattern() {
        let pats: Vec<TrackPattern> = (0..7).map(|k| pat(30 + 50 * k, 5, 350)).collect();
        let plan = plan_track_masks(&pats, 1, false, 2).unwrap();
        assert_eq!(plan, (0..7).map(|k| (if k % 2 == 0 { 1 } else { 2 }, false)).collect::<Vec<_>>());
    }

    /// One pattern, or SAMEMASK, is the request as given.
    #[test]
    fn one_pattern_or_samemask_is_the_request_as_given() {
        assert_eq!(plan_track_masks(&[pat(20, 10, 90)], 2, false, 2).unwrap(), [(2, false)]);
        assert_eq!(plan_track_masks(&[pat(0, 3, 10), pat(5, 3, 10)], 1, true, 2).unwrap(), [(1, true), (1, true)]);
    }

    /// Three masks and two tracks per period: no DEF form says it, so the plan is refused.
    #[test]
    fn a_cycle_no_def_form_can_say_is_refused() {
        let err = plan_track_masks(&[pat(0, 4, 100), pat(50, 4, 100)], 1, false, 3).unwrap_err();
        assert!(err.contains("cannot carry"), "{err}");
    }

    /// Entry `i` of odb's shared mask list comes from call `i` (X0, Y0, X1, Y1 …).
    #[test]
    fn the_mask_per_call_puts_pattern_i_mask_at_entry_i() {
        let planned = [(1, true), (2, true), (1, false)];
        let calls = mask_per_call(&planned);
        assert_eq!(calls.len(), 6);
        assert_eq!(&calls[..3], &planned);
        assert_eq!(mask_per_call(&[(2, false)]), [(2, false), (2, false)]);
    }

    #[test]
    fn a_track_mask_is_layer_first_mask_and_an_optional_samemask() {
        let m = parse_track_mask("M2:1").unwrap();
        assert_eq!(m, TrackMask { layer: "M2".into(), first_mask: 1, same_mask: false });
        assert!(parse_track_mask("M2:2:samemask").unwrap().same_mask);
        for bad in ["M2", "M2:0", "M2:4", "M2:x", ":1", "M2:1:other", "M2:1:SAMEMASK:1"] {
            assert!(parse_track_mask(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_track_mask_applies_only_to_a_multi_mask_routing_layer() {
        let m = parse_track_mask("M1:2").unwrap();
        assert!(track_mask_refusal(&m, "ROUTING", 2).is_none());
        assert!(track_mask_refusal(&m, "CUT", 2).unwrap().contains("not a routing layer"));
        assert!(track_mask_refusal(&m, "ROUTING", 1).unwrap().contains("single-mask"));
        let m3 = parse_track_mask("M1:3").unwrap();
        assert!(track_mask_refusal(&m3, "ROUTING", 2).unwrap().contains("2 masks"));
        assert!(track_mask_refusal(&m3, "ROUTING", 3).is_none());
    }
}

#[cfg(test)]
mod make_tracks_tests {
    use super::*;

    /// The plain case: no guard fires, so the arithmetic alone decides.
    #[test]
    fn a_pattern_starts_one_offset_in_and_counts_whole_pitches() {
        // die 0..1000, offset 100, pitch 100, min_width 0:
        //   count = (1000-100)/100 + 1 = 10, origin = 100, last = 100+9*100 = 1000
        //   first guard: 100 - 0 < 0 ? no.   last guard: 1000 + 0 > 1000 ? no.
        let p = track_pattern(0, 1000, 100, 100, 0).unwrap();
        assert_eq!(p, TrackPattern { origin: 100, count: 10, step: 100 });
    }

    /// ⚠️ Upstream reads a ZERO offset as "one pitch in", not as "at the die edge".
    #[test]
    fn a_zero_offset_becomes_one_pitch() {
        assert_eq!(track_pattern(0, 1000, 0, 100, 0), track_pattern(0, 1000, 100, 100, 0));
    }

    /// IFP-21/22: an offset past the die is skipped, not clamped.
    #[test]
    fn an_offset_wider_than_the_die_skips_the_layer() {
        assert_eq!(track_pattern(0, 500, 600, 100, 0), None, "upstream warns and returns");
    }

    /// ⛔ **The skip is the whole LAYER.** `makeTracks` `return`s above `findTrackGrid`, so an
    /// out-of-range offset on EITHER axis leaves the layer with no grid at all — the other axis
    /// is not created, even when it passed its own test.
    ///
    /// Measured 2026-09-01 on upstream's `make_tracks4` (die 200x200 um, both calls on metal2):
    /// the reference wrote **zero** TRACKS; planning the axes independently wrote two patterns.
    #[test]
    fn one_axis_over_the_die_suppresses_the_other_axis_too() {
        // x overflows, y is perfectly legal on its own — upstream still creates nothing.
        assert!(track_pattern(0, 1000, 100, 100, 0).is_some(), "y alone would be fine");
        assert_eq!(track_patterns(0, 500, 0, 1000, 600, 100, 100, 100, 0), Err(TrackSkip::X));

        // y overflows AFTER x has passed: upstream has computed nothing and returns.
        assert!(track_pattern(0, 1000, 100, 100, 0).is_some(), "x alone would be fine");
        assert_eq!(track_patterns(0, 1000, 0, 500, 100, 100, 600, 100, 0), Err(TrackSkip::Y));

        // X is tested first, so a layer failing both is reported as X and never as Y.
        assert_eq!(track_patterns(0, 500, 0, 500, 600, 100, 600, 100, 0), Err(TrackSkip::X));

        // Both in range: the pair is created, and each axis matches the per-axis rule exactly.
        assert_eq!(
            track_patterns(0, 1000, 0, 1000, 100, 100, 100, 100, 0),
            Ok((
                track_pattern(0, 1000, 100, 100, 0).unwrap(),
                track_pattern(0, 1000, 100, 100, 0).unwrap()
            ))
        );
    }

    /// ⛔ A layer carrying `LEF58_PITCH` is a STACK of patterns, one per track within the cell row,
    /// each repeating on the ROW HEIGHT — not one grid at the layer's own pitch.
    ///
    /// ASAP7's M2 (`PITCH 0.036 FIRSTLASTPITCH 0.045`, 1000 DBU/um, 270-DBU core row) is the
    /// reference's own witness, and `make_tracks7` is the case that carries it.
    #[test]
    fn a_first_last_pitch_layer_expands_into_a_stack_of_row_height_patterns() {
        assert_eq!(
            non_uniform_track_origins(0, 270, 36, 45),
            vec![45, 81, 117, 153, 189, 225, 270],
            "six inside the row, then one more from first_last_pitch - y_pitch"
        );
        // 261 + 45 - 36 = 270: the tail is NOT another y_pitch step.
        assert_eq!(*non_uniform_track_origins(0, 270, 36, 45).last().unwrap(), 270);

        // The die origin is carried into every call, exactly as `die_area.yMin() +` does.
        assert_eq!(non_uniform_track_origins(1000, 270, 36, 45)[0], 1045);

        // ⚠️ first_last_pitch large enough to make the count non-positive leaves ONLY the final
        // call — upstream has no guard, so neither do we. (100 - 2*70) / 36 = -40/36 = -1
        // TRUNCATING TOWARD ZERO, as C++ does since C++11, so the count is 0 rather than -1+1.
        assert_eq!(non_uniform_track_origins(0, 100, 36, 70), vec![104]);
    }

    /// The first-track guard moves the origin AND drops a track.
    #[test]
    fn an_unroutable_first_track_is_dropped_and_the_origin_moves() {
        // offset 100, min_width 400 -> 100 - 200 = -100 < 0, so origin -> 200 and count -> 9.
        // then last = 200 + 8*100 = 1000, and 1000 + 200 > 1000, so the last goes too: count 8.
        let p = track_pattern(0, 1000, 100, 100, 400).unwrap();
        assert_eq!(p, TrackPattern { origin: 200, count: 8, step: 100 });
    }

    /// ⛔ `min_width / 2` is INTEGER division. With min_width 201 the half is 100, not 100.5, so
    /// the guard does NOT fire at origin 100 — a float would make it fire and move every track.
    #[test]
    fn the_half_min_width_truncates_rather_than_rounding() {
        let p = track_pattern(0, 1000, 100, 100, 201).unwrap();
        assert_eq!(p.origin, 100, "100 - 201/2 = 100 - 100 = 0, which is not < 0");
        let q = track_pattern(0, 1000, 100, 100, 202).unwrap();
        assert_eq!(q.origin, 200, "100 - 101 = -1 < 0, so this one does move");
    }

    /// The die does not have to start at zero, and every comparison is against its own bounds.
    #[test]
    fn the_die_origin_is_carried_into_the_track_origin() {
        let p = track_pattern(500, 1000, 100, 100, 0).unwrap();
        assert_eq!(p.origin, 600, "die_min + offset");
        assert_eq!(p.count, 10);
    }

    /// Upstream's own Nangate45 numbers, so the transcription is pinned to a real technology.
    #[test]
    fn nangate45_metal1_matches_the_technologys_own_track_file() {
        // Nangate45_tech.lef: DATABASE MICRONS 2000, MANUFACTURINGGRID 0.0050 -> 10 DBU.
        // Nangate45.tracks: metal1 -x_offset 0.095 -x_pitch 0.19 -y_offset 0.07.
        assert_eq!(microns_to_mfg_grid(0.095, 2000, 10), 190);
        assert_eq!(microns_to_mfg_grid(0.19, 2000, 10), 380);
        assert_eq!(microns_to_mfg_grid(0.07, 2000, 10), 140);
    }

    /// ⛔ The double rounding is load-bearing: a value between grid steps snaps to the grid first.
    #[test]
    fn microns_snap_to_the_manufacturing_grid_before_becoming_dbu() {
        // 0.0101 um at 1000 DBU/um is 10.1 DBU; on a 5-DBU grid that is 2.02 steps -> 2 -> 10.
        assert_eq!(microns_to_mfg_grid(0.0101, 1000, 5), 10);
        // With no manufacturing grid the value is simply rounded to DBU.
        assert_eq!(microns_to_mfg_grid(0.0101, 1000, 0), 10);
        assert_eq!(microns_to_mfg_grid(0.0106, 1000, 0), 11, "no grid: plain rounding");
    }
}

/// The `vyges-ifp` command-line entry (the binary's `main`), built into the library too so a
/// suite binary can link every engine and run the one it is invoked as.
#[cfg(feature = "suite")]
#[doc(hidden)]
#[path = "main.rs"]
pub mod cli_main;

/// **R16** — power-rail phase offset of even-multiple-height sites (OpenROAD #12344).
#[cfg(test)]
mod power_offset_tests {
    use super::*;

    const BASE: &str = "FreePDK45_38x28_10R_NP_162NW_34O";

    fn base() -> Site {
        Site::plain(BASE, 380, 2800)
    }
    fn double() -> Site {
        Site::plain("DoubleExtSite", 380, 5600)
    }
    fn voter(site: &str, height: i32, bot: Rail, top: Rail) -> CoreMaster {
        CoreMaster { site: site.to_string(), height, rails: Some((bot, top)) }
    }
    /// Nangate45's single-row cells: VSS along the bottom edge, VDD along the top.
    fn nangate_cell() -> CoreMaster {
        voter(BASE, 2800, Rail::Ground, Rail::Power)
    }
    /// Upstream's `DBL_VDD_BOTH`: VDD on both edges, VSS through the middle.
    fn vdd_both() -> CoreMaster {
        voter("DoubleExtSite", 5600, Rail::Power, Rail::Power)
    }

    /// 🔑 Upstream's `multi_height_power_offset`: a 2x site with VDD on both edges over a base
    /// whose row 0 has VSS at the core edge starts ONE BASE ROW UP (IFP-0066), so its 4 rows sit
    /// at 1.4, 4.2, 7.0, 9.8 um; the base keeps its 10 rows from the edge. Sites in name order,
    /// the offset line before both IFP-0001 lines.
    #[test]
    fn an_out_of_phase_double_site_starts_one_base_row_up() {
        let core = Rect::new(0, 0, 40_000, 28_000);
        let p = plan_with_core_masters(
            core, core, &[base(), double()], RowParity::None, &[], None, &[],
            &[nangate_cell(), vdd_both()],
        )
        .expect("plans");
        assert_eq!(p.rows_per_site, vec![("DoubleExtSite".to_string(), 4), (BASE.to_string(), 10)]);
        let ys: Vec<i32> =
            p.rows.iter().filter(|r| r.site == "DoubleExtSite").map(|r| r.y).collect();
        assert_eq!(ys, vec![2800, 8400, 14_000, 19_600]);
        assert_eq!(p.rows[0].orient, "R0", "the phase counts from the first offset row");
        assert_eq!(
            p.power_offset_log,
            vec![PowerOffsetLine::Offset {
                site: "DoubleExtSite".into(),
                base: BASE.into(),
                dy: 2800
            }]
        );
        // IFP-0101 of the golden: 0..19.95 x 0..14.0 um — the core is what the rows cover.
        assert_eq!(p.core_final, Rect::new(0, 0, 39_900, 28_000));
    }

    /// The offset rows are counted over what is LEFT above the offset: a 7-row core holds three
    /// 2x rows from the edge but only two once shifted up a row.
    #[test]
    fn the_row_count_is_taken_over_the_core_above_the_offset() {
        let core = Rect::new(0, 0, 40_000, 7 * 2800);
        let p = plan_with_core_masters(
            core, core, &[base(), double()], RowParity::None, &[], None, &[],
            &[nangate_cell(), vdd_both()],
        )
        .expect("plans");
        assert_eq!(p.rows_per_site[0], ("DoubleExtSite".to_string(), 3));
        let core6 = Rect::new(0, 0, 40_000, 6 * 2800);
        let p = plan_with_core_masters(
            core6, core6, &[base(), double()], RowParity::None, &[], None, &[],
            &[nangate_cell(), vdd_both()],
        )
        .expect("plans");
        assert_eq!(p.rows_per_site[0], ("DoubleExtSite".to_string(), 2));
    }

    /// A double-height master TAGGED with the base site spans two of its rows and does not vote
    /// for the base's phase (upstream's `DBL_ON_BASE_SITE`): only height == site height counts.
    #[test]
    fn a_taller_master_on_a_site_does_not_vote_for_that_site() {
        let (off, log) = find_power_offset_sites(
            &base(), &[&double(), &base()], &[],
            &[voter(BASE, 5600, Rail::Ground, Rail::Ground), vdd_both()],
        );
        assert!(off.is_empty() && log.is_empty(), "no base vote, no offset: {off:?} {log:?}");
    }

    /// With the base site flipped, row 0 is MX and its TOP rail is at the core edge: VDD here,
    /// which is already the 2x site's bottom rail, so nothing moves.
    #[test]
    fn a_flipped_base_puts_its_top_rail_at_the_edge() {
        let (off, log) = find_power_offset_sites(
            &base(), &[&double(), &base()], &[BASE.to_string()], &[nangate_cell(), vdd_both()],
        );
        assert!(off.is_empty() && log.is_empty());
    }

    /// Bottom and top rails that differ on an even multiple cannot both match an alternating
    /// grid, so the site is reported (IFP-0068) and not moved; an ODD multiple is never
    /// considered at all (it can flip instead), and neither is a site with no voter.
    #[test]
    fn only_even_multiples_with_equal_edge_rails_are_offset() {
        let triple = Site::plain("Triple", 380, 8400);
        let quad = Site::plain("Quad", 380, 11_200);
        let (off, log) = find_power_offset_sites(
            &base(),
            &[&double(), &base(), &quad, &triple],
            &[],
            &[
                nangate_cell(),
                voter("DoubleExtSite", 5600, Rail::Ground, Rail::Power),
                voter("Triple", 8400, Rail::Power, Rail::Power),
            ],
        );
        assert!(off.is_empty());
        assert_eq!(
            log,
            vec![PowerOffsetLine::NotOffset { site: "DoubleExtSite".into(), base: BASE.into() }]
        );
    }

    /// The FIRST voter per site stands; a later disagreeing one warns once (IFP-0067, naming the
    /// standing bottom rail) and changes nothing. The warnings come before any offset line.
    #[test]
    fn the_first_voter_wins_and_a_disagreement_warns_once() {
        let (off, log) = find_power_offset_sites(
            &base(),
            &[&double(), &base()],
            &[],
            &[
                vdd_both(),
                voter("DoubleExtSite", 5600, Rail::Ground, Rail::Ground),
                voter("DoubleExtSite", 5600, Rail::Ground, Rail::Ground),
                nangate_cell(),
            ],
        );
        assert_eq!(off, vec!["DoubleExtSite".to_string()]);
        assert_eq!(
            log,
            vec![
                PowerOffsetLine::Disagree { site: "DoubleExtSite".into(), bottom: Rail::Power },
                PowerOffsetLine::Offset { site: "DoubleExtSite".into(), base: BASE.into(), dy: 2800 },
            ]
        );
    }

    /// The rails are the kinds of the lowest and highest shape centres; a tie keeps the first
    /// shape met (strict comparison), so terminal order decides it.
    #[test]
    fn rails_come_from_the_extreme_centres_and_ties_keep_the_first() {
        assert_eq!(
            infer_master_rails(&[(Rail::Power, 0), (Rail::Power, 5600), (Rail::Ground, 2800)]),
            Some((Rail::Power, Rail::Power))
        );
        assert_eq!(
            infer_master_rails(&[(Rail::Ground, 0), (Rail::Power, 0), (Rail::Power, 2800)]),
            Some((Rail::Ground, Rail::Power))
        );
        assert_eq!(infer_master_rails(&[]), None);
    }

    /// The polygon path shifts the same way (upstream's `multi_height_power_offset_polygon`).
    #[test]
    fn polygon_rows_start_above_the_offset() {
        let poly = [(0, 0), (38_000, 0), (38_000, 28_000), (0, 28_000)];
        let rows = polygon_rows(
            &double(), &poly, Rect::new(0, 0, 38_000, 28_000), RowParity::None, false, 0, 2800,
        );
        let ys: Vec<i32> = rows.iter().map(|r| r.y).collect();
        assert_eq!(ys, vec![2800, 8400, 14_000, 19_600]);
    }
}
