// SPDX-License-Identifier: GPL-2.0-or-later
//
// Parts of this file are modified translations into Rust of GNU R's C sources, and keep
// their copyright notices:
//
// GNU R: src/library/graphics/src/plot3d.c (contour label placement, persp)
//     Copyright (C) 1998--2018 The R Core Team
//
// Modifications Copyright (C) 2025-2026 Felix Andreas. This file is free software: you can
// redistribute it and/or modify it under the terms of the GNU General Public License as
// published by the Free Software Foundation, either version 2 of the License, or (at your
// option) any later version. It is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
// PARTICULAR PURPOSE. See the GNU General Public License in LICENSE at the repository root.

//! The native routines of grDevices and graphics: colours, palettes, axis ticks, convex hulls
//! and contour lines, which need no device, and the devices and the base graphics engine.
//!
//! Every device ry opens draws nothing. It keeps what R code can observe instead: the device
//! list, the device size and text metrics, and the full set of base graphics parameters,
//! which `plot.new`, `plot.window`, `layout` and the rest update as GNU R's base graphics
//! does, so scripts that plot as a side effect run to completion and read back the same
//! `par()` values.

use {
    crate::{
        engine::{self, DevDesc, Event, GEContext, GEDevDesc, Unit, guarded, guarded_sexp},
        plotmath::{adobe_symbol_code, adobe_symbol_text},
        render::{self, Format, Paper, Rect, Stroke},
    },
    bincode::{Decode, Encode},
    heap::object::{NA_INTEGER, Sexp, SexpType},
    interp::{
        builtin_libraries::{NativeCall, NativeFn},
        coerce::coerce_vector,
        format::c_general,
        sort::rsort_with_index,
        unwind::{R, error},
        values::{
            self, alloc, length, nil, scalar_bool, scalar_integer, scalar_string, string_vector,
            symbols,
        },
    },
    numeric::rmath::r_pow_di,
    std::{
        borrow::Cow,
        cell::{Cell, RefCell},
        ffi::{c_int, c_uint},
    },
};

pub const GRDEVICES_ROUTINES: &[(&str, NativeFn)] = &[
    ("rgb", do_rgb),
    ("hsv", do_hsv),
    ("hcl", do_hcl),
    ("gray", do_gray),
    ("col2rgb", do_col2rgb),
    ("RGB2hsv", do_rgb2hsv),
    ("colors", do_colors),
    ("palette", do_palette),
    ("palette2", do_palette2),
    ("chull", do_chull),
    ("contourLines", do_contour_lines),
    ("R_CreateAtVector", do_create_at_vector),
    ("R_GAxisPars", do_axis_pars),
    ("cairoProps", do_cairo_props),
    ("cairoVersion", |_| unsafe { scalar_string("") }),
    ("pangoVersion", |_| unsafe { scalar_string("") }),
    ("cairoFT", |_| unsafe { scalar_string("") }),
    ("bmVersion", do_bitmap_versions),
    ("makeQuartzDefault", |_| unsafe { scalar_bool(false) }),
    ("Type1FontInUse", |_| unsafe { scalar_bool(false) }),
    ("CIDFontInUse", |_| unsafe { scalar_bool(false) }),
    ("devcur", do_dev_cur),
    ("devnext", do_dev_next),
    ("devprev", do_dev_prev),
    ("devset", do_dev_set),
    ("devoff", do_dev_off),
    ("devholdflush", do_hold_flush),
    ("devAskNewPage", do_ask_new_page),
    ("getGraphicsEventEnv", |_| Ok(nil())),
    ("PicTeX", do_pictex),
    ("PostScript", do_postscript),
    ("XFig", do_xfig),
    ("PDF", do_pdf),
    ("devCairo", do_cairo),
    ("Quartz", |_| {
        Err(error(
            "unable to create quartz() device target, given type may not be supported",
        ))
    }),
    ("X11", do_x11),
    ("savePlot", do_device_noop),
    ("devcap", do_dev_capabilities),
    ("devcapture", do_dev_capture),
    ("devcontrol", do_dev_control),
    ("devcopy", do_dev_copy),
    ("devdisplaylist", do_dev_display_list),
    ("devsize", do_dev_size),
    ("devUp", do_dev_up),
    ("getSnapshot", do_get_snapshot),
    ("playSnapshot", do_play_snapshot),
    ("getGraphicsEvent", no_events),
    ("setGraphicsEventEnv", no_events),
    ("setPattern", do_set_pattern),
    ("setClipPath", do_set_clip_path),
    ("setMask", do_set_mask),
    ("defineGroup", do_define_group),
    ("useGroup", do_use_group),
];

pub const GRAPHICS_ROUTINES: &[(&str, NativeFn)] = &[
    ("C_BinCount", do_bin_count),
    ("C_par", do_par),
    ("C_StemLeaf", do_stem_leaf),
    // Whether contour labels follow the contour, which every device ry opens does.
    ("C_contourDef", |_| unsafe { scalar_bool(true) }),
    ("RunregisterBase", |_| Ok(nil())),
    ("C_plot_new", do_plot_new),
    ("C_plot_window", do_plot_window),
    ("C_layout", do_layout),
    ("C_axis", do_axis),
    ("C_strWidth", do_str_width),
    ("C_strHeight", do_str_height),
    ("C_convertX", do_convert_x),
    ("C_convertY", do_convert_y),
    ("C_persp", do_persp),
    ("C_dendwindow", do_dend_window),
    ("C_xspline", do_xspline),
    ("C_plotXY", do_plot_xy),
    ("C_locator", do_locator),
    ("C_identify", do_identify),
    ("C_abline", do_abline),
    ("C_arrows", do_arrows),
    ("C_box", do_box),
    ("C_clip", do_clip),
    ("C_contour", do_contour),
    ("C_dend", do_dend),
    ("C_erase", do_erase),
    ("C_filledcontour", do_filled_contour),
    ("C_image", do_image),
    ("C_mtext", do_mtext),
    ("C_path", do_path),
    ("C_polygon", do_polygon),
    ("C_raster", do_raster),
    ("C_rect", do_rect),
    ("C_segments", do_segments),
    ("C_symbols", do_symbols),
    ("C_text", do_text),
    ("C_title", do_title),
];

/// Registers base graphics with the engine and binds `.Device` and `.Devices` in base as GNU R
/// does at startup, for a session whose only device is the null device.
pub unsafe fn define_device_variables() -> R<()> {
    if BASE_SYSTEM.get() == 0 {
        engine::register_system(base_callback, |index| BASE_SYSTEM.set(index))?;
    }
    engine::publish_devices()
}

thread_local! {
    /// The index base graphics holds among the engine's graphics systems.
    static BASE_SYSTEM: Cell<usize> = const { Cell::new(0) };
}

/// Base graphics' state on one device, which the engine keeps as the system's state there:
/// the graphics parameters, and the device whose extent and character size they lay out on.
struct Device {
    dd: *mut GEDevDesc,
    /// Whether `plot.new` has run on this device, without which nothing can be drawn.
    started: bool,
    pars: Pars,
    /// The state the device's display list starts from, which a redraw restores before it
    /// replays the list, and which a snapshot records.
    saved: Saved,
    /// The region `clip()` set and the `xpd` in force then. Like GNU R's `GClip`, which
    /// resets the device clip only when `xpd` differs from the last value it clipped for, the
    /// region holds until `plot.new` or until something draws under a different `xpd`.
    clip: Option<(Rect, i32)>,
}

/// What a snapshot of base graphics holds.
#[derive(Clone, Encode, Decode)]
struct Saved {
    pars: Pars,
    started: bool,
}

/// The base graphics parameters of a device. GNU R keeps two copies, the defaults that
/// `par` sets and the current values that a high-level call's inline parameters change for
/// its duration; ry reads inline parameters straight from the call, so one copy is enough.
#[derive(Clone, Encode, Decode)]
struct Pars {
    adj: f64,
    ann: bool,
    bg: Colour,
    bty: char,
    /// `par("cex")`, GNU R's `cexbase`: the scale every text and symbol size starts from.
    cex: f64,
    /// An inline `cex` argument, GNU R's current `cex`. Most routines size text from `cex`
    /// and their own argument instead, so this scales only the dendrogram's labels.
    inline_cex: f64,
    cex_axis: f64,
    cex_lab: f64,
    cex_main: f64,
    cex_sub: f64,
    col: Colour,
    col_axis: Colour,
    col_lab: Colour,
    col_main: Colour,
    col_sub: Colour,
    crt: f64,
    err: i32,
    family: String,
    fg: Colour,
    font: i32,
    font_axis: i32,
    font_lab: i32,
    font_main: i32,
    font_sub: i32,
    lab: [i32; 3],
    las: i32,
    lend: i32,
    lheight: f64,
    ljoin: i32,
    lmitre: f64,
    lty: u32,
    lwd: f64,
    mex: f64,
    mgp: [f64; 3],
    mkh: f64,
    new: bool,
    pch: Pch,
    ps: i32,
    pty: char,
    smo: f64,
    srt: f64,
    tck: f64,
    tcl: f64,
    usr: [f64; 4],
    /// The plot region, in figure fractions, that `usr` was mapped onto when it was last set
    /// (GNU R's `win2fig`). User coordinates go through it rather than the current plot
    /// region, so changing the margins or the layout after `plot.window` moves the plot region
    /// without moving what is drawn in user coordinates until the next `plot.window`.
    window: [f64; 4],
    xaxp: [f64; 3],
    xaxs: char,
    xaxt: char,
    xlog: bool,
    xpd: i32,
    yaxp: [f64; 3],
    yaxs: char,
    yaxt: char,
    ylbias: f64,
    ylog: bool,
    outer: OuterMargins,
    margins: Margins,
    plot_region: PlotRegion,
    figure_region: FigureRegion,
    layout: Layout,
    /// The character expansion that turns margin lines into inches (`par("csi")`). `plot.new`
    /// and the layout functions set it from `cex`; setting `cex` alone leaves it.
    margin_cex: f64,
    /// Whether the plot region is square, which `pty = "s"` asks for from the next
    /// `plot.new` or region change on.
    square: bool,
}

#[derive(Clone, PartialEq, Encode, Decode)]
enum Pch {
    Code(i32),
    Text(String),
}

/// The outer margins in the unit they were last set in: lines (`oma`), inches (`omi`) or the
/// inner region as a fraction of the device (`omd`).
#[derive(Clone, Copy, Encode, Decode)]
enum OuterMargins {
    Lines([f64; 4]),
    Inches([f64; 4]),
    Inner([f64; 4]),
}

/// The figure margins in the unit they were last set in: lines (`mar`) or inches (`mai`).
#[derive(Clone, Copy, Encode, Decode)]
enum Margins {
    Lines([f64; 4]),
    Inches([f64; 4]),
}

/// How the plot region is placed in the figure: inside the margins, at a fraction of the
/// figure (`plt`), or centred with a size in inches (`pin`).
#[derive(Clone, Copy, Encode, Decode)]
enum PlotRegion {
    Margins,
    Fraction([f64; 4]),
    Size([f64; 2]),
}

/// How the figure region is placed in the inner region: the current cell of the layout, a
/// fraction of the inner region (`fig`), or centred in the layout cell with a size in inches
/// (`fin`).
#[derive(Clone, Copy, Encode, Decode)]
enum FigureRegion {
    Layout,
    Fraction([f64; 4]),
    Size([f64; 2]),
}

/// An array of figures from `mfrow`, `mfcol` or `layout`. `cells` holds the figure number of
/// each cell, row by row.
#[derive(Clone, Encode, Decode)]
struct Layout {
    rows: usize,
    columns: usize,
    cells: Vec<usize>,
    figures: usize,
    widths: Vec<f64>,
    heights: Vec<f64>,
    cm_widths: Vec<bool>,
    cm_heights: Vec<bool>,
    respect: bool,
    /// The figure being drawn, from 1; the last one before the first plot, so that the
    /// next `plot.new` starts a page.
    current: usize,
}

impl Layout {
    fn grid(rows: usize, columns: usize, by_column: bool) -> Self {
        let cells = (0..rows * columns)
            .map(|cell| {
                let (row, column) = (cell / columns, cell % columns);
                if by_column {
                    column * rows + row + 1
                } else {
                    cell + 1
                }
            })
            .collect();
        Layout {
            rows,
            columns,
            cells,
            figures: rows * columns,
            widths: vec![1.0; columns],
            heights: vec![1.0; rows],
            cm_widths: vec![false; columns],
            cm_heights: vec![false; rows],
            respect: false,
            current: rows * columns,
        }
    }
}

/// The text size reduction GNU R applies to an array of figures.
fn layout_cex(rows: usize, columns: usize) -> f64 {
    if rows >= 3 || columns >= 3 {
        0.66
    } else if rows == 2 && columns == 2 {
        0.83
    } else {
        1.0
    }
}

const BLACK: Colour = 0xFF00_0000;
const WHITE: Colour = 0xFFFF_FFFF;

/// The line type codes: four bits per dash length, the first dash in the low bits.
const LTY_BLANK: u32 = u32::MAX;
const LTY_SOLID: u32 = 0;
const LTY_DOTTED: u32 = 0x31;
const LINE_TYPES: [(&str, u32); 7] = [
    ("blank", LTY_BLANK),
    ("solid", LTY_SOLID),
    ("dashed", 0x44),
    ("dotted", LTY_DOTTED),
    ("dotdash", 0x3431),
    ("longdash", 0x37),
    ("twodash", 0x2622),
];

impl Pars {
    fn new(pointsize: f64, bg: Colour, fg: Colour) -> Self {
        Pars {
            adj: 0.5,
            ann: true,
            bg,
            bty: 'o',
            cex: 1.0,
            inline_cex: 1.0,
            cex_axis: 1.0,
            cex_lab: 1.0,
            cex_main: 1.2,
            cex_sub: 1.0,
            col: fg,
            col_axis: BLACK,
            col_lab: BLACK,
            col_main: BLACK,
            col_sub: BLACK,
            crt: 0.0,
            err: 0,
            family: String::new(),
            fg,
            font: 1,
            font_axis: 1,
            font_lab: 1,
            font_main: 2,
            font_sub: 1,
            lab: [5, 5, 7],
            las: 0,
            lend: 0,
            lheight: 1.0,
            ljoin: 0,
            lmitre: 10.0,
            lty: LTY_SOLID,
            lwd: 1.0,
            mex: 1.0,
            mgp: [3.0, 1.0, 0.0],
            mkh: 0.001,
            new: false,
            pch: Pch::Code(1),
            ps: pointsize.round() as i32,
            pty: 'm',
            smo: 1.0,
            srt: 0.0,
            tck: values::na_real(),
            tcl: -0.5,
            usr: [0.0, 1.0, 0.0, 1.0],
            window: [0.0, 1.0, 0.0, 1.0],
            xaxp: [0.0, 1.0, 5.0],
            xaxs: 'r',
            xaxt: 's',
            xlog: false,
            xpd: 0,
            yaxp: [0.0, 1.0, 5.0],
            yaxs: 'r',
            yaxt: 's',
            ylbias: 0.2,
            ylog: false,
            outer: OuterMargins::Lines([0.0; 4]),
            margins: Margins::Lines([5.1, 4.1, 4.1, 2.1]),
            plot_region: PlotRegion::Margins,
            figure_region: FigureRegion::Layout,
            layout: Layout::grid(1, 1, false),
            margin_cex: 1.0,
            square: false,
        }
    }
}

/// The parameters `par` reports but refuses to set.
const READ_ONLY_PARS: [&str; 6] = ["cin", "cra", "csi", "cxy", "din", "page"];

// Device geometry. Regions are `[x0, x1, y0, y1]` and margins `[bottom, left, top, right]`,
// as in `par`.

impl Device {
    fn dev(&self) -> &DevDesc {
        // SAFETY: base graphics' state lives as long as its device.
        unsafe { &*(*self.dd).dev }
    }

    /// The device's width and height in inches.
    fn size(&self) -> [f64; 2] {
        let dev = self.dev();
        [
            (dev.right - dev.left).abs() * dev.ipr[0],
            (dev.top - dev.bottom).abs() * dev.ipr[1],
        ]
    }

    /// The size of a horizontal device unit in inches.
    fn unit_inches(&self) -> f64 {
        self.dev().ipr[0]
    }

    /// `par("cin")`: the default character cell in inches.
    fn char_inches(&self) -> [f64; 2] {
        let dev = self.dev();
        [dev.cra[0] * dev.ipr[0], dev.cra[1] * dev.ipr[1]]
    }

    /// `par("csi")`: the height of a margin line in inches, before `mex`.
    fn line_inches(&self) -> f64 {
        self.char_inches()[1] * self.pars.margin_cex
    }

    fn outer_inches(&self) -> [f64; 4] {
        let [width, height] = self.size();
        match self.pars.outer {
            OuterMargins::Lines(lines) => {
                lines.map(|line| line * self.pars.mex * self.line_inches())
            }
            OuterMargins::Inches(inches) => inches,
            OuterMargins::Inner([x0, x1, y0, y1]) => [
                y0 * height,
                x0 * width,
                (1.0 - y1) * height,
                (1.0 - x1) * width,
            ],
        }
    }

    /// `par("omd")`: the inner region as a fraction of the device.
    fn inner_region(&self) -> [f64; 4] {
        let [width, height] = self.size();
        let [bottom, left, top, right] = self.outer_inches();
        [
            left / width,
            1.0 - right / width,
            bottom / height,
            1.0 - top / height,
        ]
    }

    fn inner_size(&self) -> [f64; 2] {
        let [x0, x1, y0, y1] = self.inner_region();
        [(x1 - x0) * self.size()[0], (y1 - y0) * self.size()[1]]
    }

    /// `par("fig")`: the figure region as a fraction of the inner region.
    fn figure_region(&self) -> [f64; 4] {
        let inner = self.inner_size();
        let cell = layout_region(&self.pars.layout, inner);
        match self.pars.figure_region {
            FigureRegion::Layout => cell,
            FigureRegion::Fraction(region) => region,
            FigureRegion::Size([width, height]) => {
                let centre = [(cell[0] + cell[1]) / 2.0, (cell[2] + cell[3]) / 2.0];
                let half = [width / inner[0] / 2.0, height / inner[1] / 2.0];
                [
                    centre[0] - half[0],
                    centre[0] + half[0],
                    centre[1] - half[1],
                    centre[1] + half[1],
                ]
            }
        }
    }

    /// `par("fin")`.
    fn figure_size(&self) -> [f64; 2] {
        let [x0, x1, y0, y1] = self.figure_region();
        let inner = self.inner_size();
        [(x1 - x0) * inner[0], (y1 - y0) * inner[1]]
    }

    /// `par("mai")`.
    fn margin_inches(&self) -> [f64; 4] {
        match self.pars.margins {
            Margins::Lines(lines) => lines.map(|line| line * self.pars.mex * self.line_inches()),
            Margins::Inches(inches) => inches,
        }
    }

    /// `par("plt")`: the plot region as a fraction of the figure region.
    fn plot_region(&self) -> [f64; 4] {
        let [width, height] = self.figure_size();
        let region = match self.pars.plot_region {
            PlotRegion::Fraction(region) => region,
            PlotRegion::Size(size) => {
                let half = [size[0] / width / 2.0, size[1] / height / 2.0];
                [0.5 - half[0], 0.5 + half[0], 0.5 - half[1], 0.5 + half[1]]
            }
            PlotRegion::Margins => {
                let [bottom, left, top, right] = self.margin_inches();
                [
                    left / width,
                    1.0 - right / width,
                    bottom / height,
                    1.0 - top / height,
                ]
            }
        };
        if !self.pars.square {
            return region;
        }
        let plot = [
            (region[1] - region[0]) * width,
            (region[3] - region[2]) * height,
        ];
        let side = plot[0].min(plot[1]);
        let centre = [(region[0] + region[1]) / 2.0, (region[2] + region[3]) / 2.0];
        let half = [side / width / 2.0, side / height / 2.0];
        [
            centre[0] - half[0],
            centre[0] + half[0],
            centre[1] - half[1],
            centre[1] + half[1],
        ]
    }

    /// `par("pin")`.
    fn plot_size(&self) -> [f64; 2] {
        let [x0, x1, y0, y1] = self.plot_region();
        let figure = self.figure_size();
        [(x1 - x0) * figure[0], (y1 - y0) * figure[1]]
    }

    /// The width of the user coordinate range of each axis, in data units rather than
    /// decades on a log axis, as `par("cxy")` measures it.
    fn user_extent(&self) -> [f64; 2] {
        let usr = self.pars.usr;
        let extent = |low: f64, high: f64, log: bool| {
            if log {
                10f64.powf(high) - 10f64.powf(low)
            } else {
                high - low
            }
        };
        [
            extent(usr[0], usr[1], self.pars.xlog),
            extent(usr[2], usr[3], self.pars.ylog),
        ]
    }

    /// Whether the next `plot.new` starts a new page (`par("page")`).
    fn page(&self) -> bool {
        !self.pars.new && self.pars.layout.current == self.pars.layout.figures
    }

    /// The device coordinates of the corners of the device.
    fn device_extent(&self) -> [f64; 4] {
        let dev = self.dev();
        [dev.left, dev.right, dev.bottom, dev.top]
    }

    /// A point in inches from the device's bottom-left corner in device units.
    fn to_device(&self, [x, y]: [f64; 2]) -> [f64; 2] {
        let dev = self.dev();
        let x = dev.left + x / dev.ipr[0] * (dev.right - dev.left).signum();
        let y = dev.bottom + y / dev.ipr[1] * (dev.top - dev.bottom).signum();
        [x, y]
    }
}

/// The region of the layout's current figure as a fraction of an inner region of `inner`
/// inches. Centimetre widths and heights are absolute; the others share the rest in
/// proportion, at the same scale in both directions when the layout respects them.
fn layout_region(layout: &Layout, inner: [f64; 2]) -> [f64; 4] {
    let absolute = |sizes: &[f64], cm: &[bool]| -> f64 {
        sizes
            .iter()
            .zip(cm)
            .filter(|(_, cm)| **cm)
            .map(|(size, _)| size / 2.54)
            .sum()
    };
    let relative = |sizes: &[f64], cm: &[bool]| -> f64 {
        sizes
            .iter()
            .zip(cm)
            .filter(|(_, cm)| !**cm)
            .map(|(size, _)| *size)
            .sum()
    };
    let fixed = [
        absolute(&layout.widths, &layout.cm_widths),
        absolute(&layout.heights, &layout.cm_heights),
    ];
    let shares = [
        relative(&layout.widths, &layout.cm_widths),
        relative(&layout.heights, &layout.cm_heights),
    ];
    let mut scale = [0, 1].map(|axis| {
        if shares[axis] > 0.0 {
            (inner[axis] - fixed[axis]).max(0.0) / shares[axis]
        } else {
            0.0
        }
    });
    if layout.respect {
        let common = scale[0].min(scale[1]);
        scale = [common, common];
    }
    let inches = |sizes: &[f64], cm: &[bool], scale: f64| -> Vec<f64> {
        sizes
            .iter()
            .zip(cm)
            .map(|(size, cm)| if *cm { size / 2.54 } else { size * scale })
            .collect()
    };
    let widths = inches(&layout.widths, &layout.cm_widths, scale[0]);
    let heights = inches(&layout.heights, &layout.cm_heights, scale[1]);
    let offset = [
        (inner[0] - widths.iter().sum::<f64>()) / 2.0,
        (inner[1] - heights.iter().sum::<f64>()) / 2.0,
    ];
    let mut rows = (usize::MAX, 0);
    let mut columns = (usize::MAX, 0);
    for (cell, figure) in layout.cells.iter().enumerate() {
        if *figure == layout.current {
            let (row, column) = (cell / layout.columns, cell % layout.columns);
            rows = (rows.0.min(row), rows.1.max(row));
            columns = (columns.0.min(column), columns.1.max(column));
        }
    }
    if rows.0 == usize::MAX {
        return [0.0, 1.0, 0.0, 1.0];
    }
    let left = offset[0] + widths[..columns.0].iter().sum::<f64>();
    let right = left + widths[columns.0..=columns.1].iter().sum::<f64>();
    let top = offset[1] + heights[..rows.0].iter().sum::<f64>();
    let bottom = top + heights[rows.0..=rows.1].iter().sum::<f64>();
    [
        left / inner[0],
        right / inner[0],
        1.0 - bottom / inner[1],
        1.0 - top / inner[1],
    ]
}

/// The row and column of the top-left cell of the layout's current figure, from 1.
fn current_cell(layout: &Layout) -> [usize; 2] {
    layout
        .cells
        .iter()
        .position(|figure| *figure == layout.current)
        .map_or([1, 1], |cell| {
            [cell / layout.columns + 1, cell % layout.columns + 1]
        })
}

// Base graphics as a graphics system of the engine.

/// Runs `action` on base graphics' state on the current device, opening the default device
/// first when only the null device exists, as GNU R does for every routine that needs a device.
unsafe fn with_device<T>(action: impl FnOnce(&mut Device) -> R<T>) -> R<T> {
    let dd = engine::current_device()?;
    action(&mut *base_state(dd)?)
}

/// Like [`with_device`], for a routine that draws: drawing makes the next `plot.new` move to
/// a fresh figure even after `par(new = TRUE)`.
unsafe fn with_plot<T>(action: impl FnOnce(&mut Device) -> R<T>) -> R<T> {
    with_started_plot(|device| {
        device.pars.new = false;
        action(device)
    })
}

/// Like [`with_device`], for a routine that needs the coordinates of a plot started with
/// `plot.new`.
unsafe fn with_started_plot<T>(action: impl FnOnce(&mut Device) -> R<T>) -> R<T> {
    with_device(|device| {
        if !device.started {
            return Err(error("plot.new has not been called yet"));
        }
        action(device)
    })
}

/// Base graphics' state on `dd`.
unsafe fn base_state(dd: *mut GEDevDesc) -> R<*mut Device> {
    let state = engine::system_state(dd, BASE_SYSTEM.get()).cast::<Device>();
    if state.is_null() {
        return Err(error("base graphics is not registered with the device"));
    }
    Ok(state)
}

/// What the engine calls base graphics through: it keeps base graphics' state on each device,
/// saves it where a display list starts, and restores it before a redraw replays the list.
unsafe extern "C" fn base_callback(event: c_int, dd: *mut GEDevDesc, data: Sexp) -> Option<Sexp> {
    match base_event(event, dd, data) {
        Ok(value) => Some(value),
        Err(unwind) => {
            engine::fail_with(unwind);
            None
        }
    }
}

unsafe fn base_event(event: c_int, dd: *mut GEDevDesc, data: Sexp) -> R<Sexp> {
    let index = BASE_SYSTEM.get();
    let descriptor = (*dd)
        .gesd
        .get(index)
        .copied()
        .unwrap_or(std::ptr::null_mut());
    if descriptor.is_null() {
        return Ok(nil());
    }
    let state = (*descriptor).system_specific.cast::<Device>();
    if event == Event::InitState as c_int {
        let dev = &*(*dd).dev;
        let pars = Pars::new(dev.startps, dev.startfill as Colour, dev.startcol as Colour);
        let device = Device {
            dd,
            started: false,
            saved: Saved {
                pars: pars.clone(),
                started: false,
            },
            pars,
            clip: None,
        };
        (*descriptor).system_specific = Box::into_raw(Box::new(device)).cast();
        return scalar_bool(true);
    }
    if state.is_null() {
        return Ok(nil());
    }
    match event {
        _ if event == Event::FinaliseState as c_int => {
            (*descriptor).system_specific = std::ptr::null_mut();
            drop(Box::from_raw(state));
        }
        _ if event == Event::SaveState as c_int => {
            (*state).saved = Saved {
                pars: (*state).pars.clone(),
                started: (*state).started,
            };
        }
        _ if event == Event::RestoreState as c_int => restore_saved(&mut *state),
        _ if event == Event::CopyState as c_int => {
            // The engine calls this on the device copied from, to hand its state to the
            // current device.
            let target = base_state(engine::current_device()?)?;
            if target != state {
                (*target).saved = (*state).saved.clone();
                restore_saved(&mut *target);
            }
        }
        _ if event == Event::SaveSnapshotState as c_int => {
            return snapshot_state(&(*state).saved);
        }
        _ if event == Event::RestoreSnapshotState as c_int => {
            if let Some(saved) = snapshot_saved(data)? {
                (*state).saved = saved;
                restore_saved(&mut *state);
            }
        }
        _ if event == Event::CheckPlot as c_int => return scalar_bool(true),
        _ => {}
    }
    Ok(nil())
}

fn restore_saved(device: &mut Device) {
    device.pars = device.saved.pars.clone();
    device.started = device.saved.started;
    device.clip = None;
}

/// Base graphics' part of a `recordPlot()` snapshot: the saved state encoded into a raw vector
/// that carries `pkgName`, as GNU R's does. Its bytes depend only on the state, so two snapshots
/// of one plot are `identical()`, which is how evaluate and knitr tell a new plot from an old one.
unsafe fn snapshot_state(saved: &Saved) -> R<Sexp> {
    let mut bytes = SNAPSHOT_MAGIC.to_vec();
    bincode::encode_into_std_write(saved, &mut bytes, bincode::config::standard())
        .map_err(|failure| error(format!("cannot save the graphics state: {failure}")))?;
    let value = values::alloc(SexpType::Raw, bytes.len())?;
    values::raws_mut(value).copy_from_slice(&bytes);
    values::set_attr(
        value,
        values::install("pkgName")?,
        scalar_string("graphics")?,
    )?;
    Ok(value)
}

/// Marks a graphics state ry encoded, since a snapshot GNU R saved holds its own raw layout.
const SNAPSHOT_MAGIC: &[u8; 8] = b"ry-base\x01";

/// The base graphics state in a snapshot's list of system states, which follow its display
/// list. A state ry did not record, such as one from a snapshot GNU R saved, is skipped.
unsafe fn snapshot_saved(snapshot: Sexp) -> R<Option<Saved>> {
    if snapshot.kind() != SexpType::List {
        return Ok(None);
    }
    for index in 1..length(snapshot) {
        let state = snapshot.element(index);
        if state.kind() != SexpType::Raw {
            continue;
        }
        if let Some(encoded) = values::raws(state).strip_prefix(SNAPSHOT_MAGIC)
            && let Ok((saved, _)) =
                bincode::decode_from_slice::<Saved, _>(encoded, bincode::config::standard())
        {
            return Ok(Some(saved));
        }
    }
    Ok(None)
}

// grDevices: opening devices.

/// The paper sizes `postscript`, `xfig` and `pdf` know, in inches.
fn paper_size(paper: &str) -> Option<Paper> {
    let a4 = [21.0 / 2.54, 29.7 / 2.54];
    let (name, size) = match paper.to_ascii_lowercase().as_str() {
        "a4" => ("a4", a4),
        "a4r" => ("a4r", [a4[1], a4[0]]),
        "letter" => ("letter", [8.5, 11.0]),
        "us" => ("us", [8.5, 11.0]),
        "usr" => ("usr", [11.0, 8.5]),
        "legal" => ("legal", [8.5, 14.0]),
        "executive" => ("executive", [7.25, 10.5]),
        _ => return None,
    };
    Some(Paper { name, size })
}

/// The size of a paper device: the given width and height, or the paper less a quarter-inch
/// margin all round when they are zero, turned sideways when `horizontal`.
unsafe fn paper_device_size(paper: Sexp, width: Sexp, height: Sexp, horizontal: bool) -> [f64; 2] {
    let given = [
        values::as_real_scalar(width),
        values::as_real_scalar(height),
    ];
    if given.iter().all(|size| size.is_finite() && *size > 0.0) {
        return given;
    }
    let [paper_width, paper_height] =
        named_paper(paper).map_or([21.0 / 2.54, 29.7 / 2.54], |paper| paper.size);
    let size = [paper_width - 0.5, paper_height - 0.5];
    if horizontal { [size[1], size[0]] } else { size }
}

/// The size of the paper a `paper` argument names, with `"default"` taken from
/// `getOption("papersize")`, or `None` for `"special"`.
unsafe fn named_paper(paper: Sexp) -> Option<Paper> {
    let mut paper =
        values::first_string(paper).map_or_else(String::new, |paper| paper.into_owned());
    if paper == "default" {
        paper = values::first_string(interp::envir::get_option("papersize"))
            .map_or_else(|| "a4".to_owned(), |paper| paper.into_owned());
    }
    paper_size(&paper)
}

unsafe fn colour_arg(value: Sexp, default: Colour) -> R<Colour> {
    if value == nil() || length(value) == 0 {
        return Ok(default);
    }
    colour_element(value, 0)
}

/// The file a device's `file` argument names: `NULL` and `""` name none.
unsafe fn device_file(file: Sexp) -> Option<String> {
    values::first_string(file)
        .filter(|name| file.kind() == SexpType::String && !name.is_empty())
        .map(|name| name.into_owned())
}

/// `pdf(file, paper, family, encoding, bg, fg, width, height, pointsize, ...)`.
unsafe fn do_pdf(call: &NativeCall<'_>) -> R<Sexp> {
    let size = paper_device_size(call.arg(1), call.arg(6), call.arg(7), false);
    let spec = render::DeviceSpec {
        name: "pdf",
        file: device_file(call.arg(0)),
        format: Some(Format::Pdf),
        size,
        unit_inches: 1.0 / 72.0,
        y_down: false,
        pointsize: values::as_real_scalar(call.arg(8)),
        bg: colour_arg(call.arg(4), TRANSPARENT_WHITE)?,
        fg: colour_arg(call.arg(5), BLACK)?,
        title: values::first_string(call.arg(11))
            .map_or_else(String::new, |title| title.into_owned()),
        quality: 75,
    };
    render::open_device(spec)?;
    Ok(nil())
}

/// `postscript(file, paper, family, encoding, bg, fg, width, height, horizontal, pointsize,
/// ...)`.
unsafe fn do_postscript(call: &NativeCall<'_>) -> R<Sexp> {
    let horizontal = values::as_logical_scalar(call.arg(8)) == 1;
    let size = paper_device_size(call.arg(1), call.arg(6), call.arg(7), horizontal);
    // A special paper is the page itself, turned with it.
    let paper = named_paper(call.arg(1)).unwrap_or(Paper {
        name: "special",
        size: if horizontal { [size[1], size[0]] } else { size },
    });
    let spec = render::DeviceSpec {
        name: "postscript",
        file: device_file(call.arg(0)),
        format: Some(Format::Postscript {
            onefile: values::as_logical_scalar(call.arg(10)) != 0,
            paper: Some(paper),
            landscape: horizontal,
        }),
        size,
        unit_inches: 1.0 / 72.0,
        y_down: false,
        pointsize: values::as_real_scalar(call.arg(9)),
        bg: colour_arg(call.arg(4), TRANSPARENT_WHITE)?,
        fg: colour_arg(call.arg(5), BLACK)?,
        title: values::first_string(call.arg(14))
            .map_or_else(String::new, |title| title.into_owned()),
        quality: 75,
    };
    render::open_device(spec)?;
    Ok(nil())
}

/// `xfig(file, paper, family, bg, fg, width, height, horizontal, pointsize, ...)`.
unsafe fn do_xfig(call: &NativeCall<'_>) -> R<Sexp> {
    let horizontal = values::as_logical_scalar(call.arg(7)) == 1;
    let spec = render::DeviceSpec {
        name: "xfig",
        file: device_file(call.arg(0)),
        format: None,
        size: paper_device_size(call.arg(1), call.arg(5), call.arg(6), horizontal),
        unit_inches: 1.0 / 72.0,
        y_down: false,
        pointsize: values::as_real_scalar(call.arg(8)),
        bg: colour_arg(call.arg(3), TRANSPARENT_WHITE)?,
        fg: colour_arg(call.arg(4), BLACK)?,
        title: String::new(),
        quality: 75,
    };
    render::open_device(spec)?;
    Ok(nil())
}

/// `pictex(file, bg, fg, width, height, debug)`, whose text is always ten points.
unsafe fn do_pictex(call: &NativeCall<'_>) -> R<Sexp> {
    let spec = render::DeviceSpec {
        name: "pictex",
        file: device_file(call.arg(0)),
        format: None,
        size: [
            values::as_real_scalar(call.arg(3)),
            values::as_real_scalar(call.arg(4)),
        ],
        unit_inches: 1.0 / 72.0,
        y_down: false,
        pointsize: 10.0,
        bg: colour_arg(call.arg(1), WHITE)?,
        fg: colour_arg(call.arg(2), BLACK)?,
        title: String::new(),
        quality: 75,
    };
    render::open_device(spec)?;
    Ok(nil())
}

/// `devCairo(file, type, width, height, pointsize, bg, res, ...)`: the bitmap devices take
/// pixels at `res` pixels per inch, the vector ones (svg, cairo_pdf, cairo_ps) big points.
unsafe fn do_cairo(call: &NativeCall<'_>) -> R<Sexp> {
    let (name, bitmap, format) = match values::as_integer_scalar(call.arg(1)) {
        2 | 5 => ("png", true, Some(Format::Png)),
        3 => ("jpeg", true, Some(Format::Jpeg)),
        4 => ("svg", false, Some(Format::Svg)),
        6 => ("cairo_pdf", false, Some(Format::Pdf)),
        7 => (
            "cairo_ps",
            false,
            Some(Format::Postscript {
                onefile: true,
                paper: None,
                landscape: false,
            }),
        ),
        8 => ("tiff", true, Some(Format::Tiff)),
        9 => ("bmp", true, Some(Format::Bmp)),
        _ => return Err(error("invalid type for cairo device")),
    };
    let resolution = values::as_real_scalar(call.arg(6));
    let resolution = if bitmap && resolution.is_finite() && resolution > 0.0 {
        resolution
    } else {
        72.0
    };
    let pixels = [
        values::as_real_scalar(call.arg(2)),
        values::as_real_scalar(call.arg(3)),
    ];
    let spec = render::DeviceSpec {
        name,
        file: device_file(call.arg(0)),
        format,
        size: pixels.map(|count| count / resolution),
        unit_inches: 1.0 / resolution,
        y_down: true,
        pointsize: values::as_real_scalar(call.arg(4)),
        bg: colour_arg(call.arg(5), WHITE)?,
        fg: BLACK,
        title: String::new(),
        quality: jpeg_quality(values::as_integer_scalar(call.arg(8))),
    };
    render::open_device(spec)?;
    Ok(nil())
}

/// `X11(display, width, height, pointsize, ..., bg, ..., res, ...)`: only the bitmap files
/// that `png(type = "Xlib")` and friends name as `png::file` can open, since ry has no
/// display.
unsafe fn do_x11(call: &NativeCall<'_>) -> R<Sexp> {
    let display =
        values::first_string(call.arg(0)).map_or_else(String::new, |text| text.into_owned());
    let Some((kind, rest)) = display.split_once("::") else {
        return Err(error("unable to start device X11"));
    };
    let (name, format) = match kind {
        "png" => ("png", Some(Format::Png)),
        "jpeg" => ("jpeg", Some(Format::Jpeg)),
        "bmp" => ("bmp", Some(Format::Bmp)),
        "tiff" => ("tiff", Some(Format::Tiff)),
        _ => return Err(error("unable to start device X11")),
    };
    // `jpeg` and `tiff` put their quality or compression before the file name.
    let (option, file) = rest
        .split_once(':')
        .filter(|_| kind != "png" && kind != "bmp")
        .unwrap_or(("", rest));
    let quality = if kind == "jpeg" {
        jpeg_quality(option.parse().unwrap_or(75))
    } else {
        75
    };
    let resolution = values::as_real_scalar(call.arg(10));
    let resolution = if resolution.is_finite() && resolution > 0.0 {
        resolution
    } else {
        72.0
    };
    let pixels = [
        values::as_real_scalar(call.arg(1)),
        values::as_real_scalar(call.arg(2)),
    ];
    let spec = render::DeviceSpec {
        name,
        file: Some(file.to_owned()).filter(|file| !file.is_empty()),
        format,
        size: pixels.map(|count| count / resolution),
        unit_inches: 1.0 / resolution,
        y_down: true,
        pointsize: values::as_real_scalar(call.arg(3)),
        bg: colour_arg(call.arg(7), WHITE)?,
        fg: BLACK,
        title: String::new(),
        quality,
    };
    render::open_device(spec)?;
    Ok(nil())
}

/// A `quality` argument as a JPEG quality from 1 to 100, 75 when it is missing.
fn jpeg_quality(quality: i32) -> u8 {
    if quality == NA_INTEGER {
        75
    } else {
        quality.clamp(1, 100) as u8
    }
}

// grDevices: the device list.

/// A device argument as a slot in the device table, the null device for anything else.
unsafe fn device_slot(value: Sexp) -> usize {
    let number = values::as_integer_scalar(value);
    if number == NA_INTEGER || number < 1 {
        0
    } else {
        (number as usize - 1).min(engine::MAX_DEVICES - 1)
    }
}

unsafe fn device_result(slot: usize) -> R<Sexp> {
    scalar_integer(slot as i32 + 1)
}

unsafe fn do_dev_cur(_: &NativeCall<'_>) -> R<Sexp> {
    device_result(engine::current_number())
}

unsafe fn do_dev_next(call: &NativeCall<'_>) -> R<Sexp> {
    if values::as_integer_scalar(call.arg(0)) == NA_INTEGER {
        return Err(error("NA argument is invalid"));
    }
    device_result(engine::next_device(device_slot(call.arg(0))))
}

unsafe fn do_dev_prev(call: &NativeCall<'_>) -> R<Sexp> {
    if values::as_integer_scalar(call.arg(0)) == NA_INTEGER {
        return Err(error("NA argument is invalid"));
    }
    device_result(engine::previous_device(device_slot(call.arg(0))))
}

/// `dev.set(which)`: makes `which` current, or the next open device after it when it is not
/// open.
unsafe fn do_dev_set(call: &NativeCall<'_>) -> R<Sexp> {
    device_result(engine::select_device(device_slot(call.arg(0)))?)
}

/// `dev.off(which)`: closes `which`, which writes its file; when it was current, the next open
/// device becomes current.
unsafe fn do_dev_off(call: &NativeCall<'_>) -> R<Sexp> {
    engine::kill_device(device_slot(call.arg(0)))?;
    Ok(nil())
}

/// The current device's extent `[left, right, bottom, top]` in device units, as its `size`
/// callback reports it.
unsafe fn device_extent() -> R<[f64; 4]> {
    let dd = engine::current_device()?;
    let dev = (*dd).dev;
    let [mut left, mut right, mut bottom, mut top] =
        [(*dev).left, (*dev).right, (*dev).bottom, (*dev).top];
    if let Some(size) = (*dev).size {
        guarded(|| size(&mut left, &mut right, &mut bottom, &mut top, dev))?;
    }
    Ok([left, right, bottom, top])
}

/// `dev.size()`: the device's width and height in device units.
unsafe fn do_dev_size(_: &NativeCall<'_>) -> R<Sexp> {
    let [left, right, bottom, top] = device_extent()?;
    values::real_vector(&[(right - left).abs(), (bottom - top).abs()])
}

unsafe fn do_dev_up(_: &NativeCall<'_>) -> R<Sexp> {
    let [_, _, bottom, top] = device_extent()?;
    scalar_bool(top > bottom)
}

/// `dev.control(enable)`: empties the display list and turns it on or off.
unsafe fn do_dev_control(call: &NativeCall<'_>) -> R<Sexp> {
    let enable = values::as_logical_scalar(call.arg(0));
    if enable == NA_INTEGER {
        return Err(error("invalid argument"));
    }
    let dd = engine::current_device()?;
    engine::init_display_list(dd)?;
    (*dd).display_list_on = c_int::from(enable != 0);
    scalar_bool(enable != 0)
}

unsafe fn do_dev_display_list(_: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    scalar_bool((*dd).display_list_on != 0)
}

/// `dev.copy()`'s last step: replays device `which`'s display list on the current device.
unsafe fn do_dev_copy(call: &NativeCall<'_>) -> R<Sexp> {
    engine::copy_display_list(device_slot(call.arg(0)))?;
    Ok(nil())
}

/// `dev.capabilities()`: fills the list `dev.capabilities` passes in, in the order of GNU R's
/// `R_GE_capability_*` indices, with what the device declares; a device of a recent enough
/// version then refines the list itself. The list's length is the base R's: R 4.6 added
/// `variableFonts` as a 14th entry, and an R 4.3 base passes 13.
unsafe fn do_dev_capabilities(call: &NativeCall<'_>) -> R<Sexp> {
    const MINIMUM: usize = 13;
    let dd = engine::current_device()?;
    let dev = &*(*dd).dev;
    let given = call.arg(0);
    let capabilities = if given.kind() == SexpType::List && length(given) >= MINIMUM {
        given
    } else {
        alloc(SexpType::List, MINIMUM)?
    };
    interp::heap().root(capabilities);
    let declared = |present: bool, value: c_int| if present { value } else { 1 };
    let since = |version: c_int| {
        if dev.device_version < version {
            0
        } else {
            NA_INTEGER
        }
    };
    let group = since(engine::VERSION_GROUP);
    let codes: [&[i32]; MINIMUM + 1] = [
        &[dev.have_transparency],
        &[dev.have_transparent_bg],
        &[declared(dev.raster.is_some(), dev.have_raster)],
        &[declared(dev.cap.is_some(), dev.have_capture)],
        &[declared(dev.locator.is_some(), dev.have_locator)],
        &[
            dev.can_gen_mouse_down,
            dev.can_gen_mouse_move,
            dev.can_gen_mouse_up,
            dev.can_gen_keybd,
        ],
        &[NA_INTEGER],
        &[NA_INTEGER],
        &[NA_INTEGER],
        &[group],
        &[group],
        &[group],
        &[since(engine::VERSION_GLYPHS)],
        &[since(engine::VERSION_FONT_VARIATIONS)],
    ];
    let filled = length(capabilities).min(codes.len());
    for (index, code) in codes.iter().take(filled).enumerate() {
        values::set_elt(capabilities, index, values::integer_vector(code)?);
    }
    match dev.capabilities {
        Some(refine) if dev.device_version >= engine::VERSION_GROUP => {
            guarded_sexp(|| refine(capabilities))
        }
        _ => Ok(capabilities),
    }
}

/// `dev.capture(native)`: the device's image as a `nativeRaster`, or as a matrix of colour
/// names; `NULL` when the device cannot capture.
unsafe fn do_dev_capture(call: &NativeCall<'_>) -> R<Sexp> {
    let native = values::as_logical_scalar(call.arg(0)) == 1;
    let dd = engine::current_device()?;
    let raster = engine::capture(dd)?;
    if raster == nil() {
        return Ok(raster);
    }
    interp::heap().root(raster);
    if native {
        values::set_attr(raster, symbols().class, scalar_string("nativeRaster")?)?;
        return Ok(raster);
    }
    let dim = values::get_attr(raster, symbols().dim);
    let [rows, columns] = match values::ints(dim) {
        [rows, columns] if *rows >= 0 && *columns >= 0 => [*rows as usize, *columns as usize],
        _ => return Err(error("invalid captured raster")),
    };
    let pixels = values::ints(raster);
    // A raster is stored by rows and a matrix by columns.
    let mut names = vec![String::new(); rows * columns];
    for (index, pixel) in pixels.iter().enumerate().take(rows * columns) {
        let (row, column) = (index / columns, index % columns);
        names[column * rows + row] = colour_name(*pixel as Colour);
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let image = string_vector(&names)?;
    interp::heap().root(image);
    values::set_attr(
        image,
        symbols().dim,
        values::integer_vector(&[rows as i32, columns as i32])?,
    )?;
    Ok(image)
}

unsafe fn do_get_snapshot(_: &NativeCall<'_>) -> R<Sexp> {
    engine::create_snapshot(engine::current_device()?)
}

unsafe fn do_play_snapshot(call: &NativeCall<'_>) -> R<Sexp> {
    engine::play_snapshot(call.arg(0), engine::current_device()?)?;
    Ok(nil())
}

/// `dev.hold()` and `dev.flush()`: the device's hold level after the change, 0 for a device
/// that does not buffer.
unsafe fn do_hold_flush(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    let dev = (*dd).dev;
    let level = values::as_integer_scalar(call.arg(0));
    let level = match (*dev).holdflush {
        Some(holdflush) if level != NA_INTEGER => guarded(|| holdflush(dev, level))?,
        _ => 0,
    };
    scalar_integer(level)
}

/// `devAskNewPage(ask)`: the current device's setting before the call.
unsafe fn do_ask_new_page(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    let old = engine::ask(dd);
    let ask = call.arg(0);
    if ask == nil() {
        interp::interp().visible = true;
    } else {
        let value = values::as_logical_scalar(ask);
        if value == NA_INTEGER {
            return Err(error("invalid 'ask' argument"));
        }
        engine::set_ask(dd, value == 1);
        interp::interp().visible = false;
    }
    scalar_bool(old)
}

// grDevices: patterns, clipping paths, masks and groups, which the device implements. While
// the device collects a path's outline, none of them applies.

unsafe fn do_set_pattern(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    let dev = (*dd).dev;
    match (*dev).set_pattern {
        Some(set_pattern) if (*dd).appending == 0 => guarded_sexp(|| set_pattern(call.arg(0), dev)),
        _ => Ok(nil()),
    }
}

unsafe fn do_set_clip_path(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    if (*dd).appending != 0 {
        interp::conditions::warning("Clipping path ignored (device is appending path)")?;
        return Ok(nil());
    }
    let dev = (*dd).dev;
    let Some(set_clip_path) = (*dev).set_clip_path else {
        return Ok(nil());
    };
    (*dd).appending = 1;
    let result = guarded_sexp(|| set_clip_path(call.arg(0), call.arg(1), dev));
    (*dd).appending = 0;
    result
}

unsafe fn do_set_mask(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    let mask = call.arg(0);
    if (*dd).appending != 0 && mask != nil() {
        interp::conditions::warning("Mask ignored (device is appending path)")?;
        return Ok(nil());
    }
    let dev = (*dd).dev;
    match (*dev).set_mask {
        Some(set_mask) => guarded_sexp(|| set_mask(mask, call.arg(1), dev)),
        None => Ok(nil()),
    }
}

unsafe fn do_define_group(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    let dev = (*dd).dev;
    if (*dev).device_version < engine::VERSION_GROUP {
        return Ok(nil());
    }
    if (*dd).appending != 0 {
        interp::conditions::warning("Group definition ignored (device is appending path)")?;
        return Ok(nil());
    }
    let operator = values::as_integer_scalar(call.arg(1));
    match (*dev).define_group {
        Some(define_group) => {
            guarded_sexp(|| define_group(call.arg(0), operator, call.arg(2), dev))
        }
        None => Ok(nil()),
    }
}

unsafe fn do_use_group(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    let dev = (*dd).dev;
    engine::mode(1, dd)?;
    if (*dev).device_version >= engine::VERSION_GROUP {
        if (*dd).appending != 0 {
            interp::conditions::warning("Group use ignored (device is appending path)")?;
        } else if let Some(use_group) = (*dev).use_group {
            guarded(|| use_group(call.arg(0), call.arg(1), dev))?;
        }
    }
    engine::mode(0, dd)?;
    Ok(nil())
}

unsafe fn no_events(_: &NativeCall<'_>) -> R<Sexp> {
    Err(error("graphics device does not support graphics events"))
}

/// The routines that change a device's state without drawing: they need a device.
unsafe fn do_device_noop(_: &NativeCall<'_>) -> R<Sexp> {
    with_device(|_| Ok(()))?;
    Ok(nil())
}

// graphics: par.

/// `par(args)`: each named element sets that parameter and reports its old value, and each
/// unnamed string queries one.
unsafe fn do_par(call: &NativeCall<'_>) -> R<Sexp> {
    let args = call.arg(0);
    let count = if args.kind() == SexpType::List {
        length(args)
    } else {
        0
    };
    let names = values::names(args);
    let mut warnings = Vec::new();
    let mut entries: Vec<(String, ParValue)> = Vec::with_capacity(count);
    with_device(|device| {
        for index in 0..count {
            let value = values::list_elt(args, index);
            let tag = if names == nil() {
                None
            } else {
                values::string_at(names, index).filter(|name| !name.is_empty())
            };
            match tag {
                Some(name) => {
                    let old = get_par(device, &name);
                    if old.is_none() {
                        warnings.push(format!("\"{name}\" is not a graphical parameter"));
                    } else if READ_ONLY_PARS.contains(&&*name) {
                        warnings.push(format!("graphical parameter \"{name}\" cannot be set"));
                    } else {
                        set_par(device, &name, value, &mut warnings)?;
                    }
                    entries.push((name.into_owned(), old.unwrap_or(ParValue::Null)));
                }
                None => {
                    let query = if value.kind() == SexpType::String {
                        values::string_at(value, 0).map(|name| name.into_owned())
                    } else {
                        None
                    };
                    match query {
                        Some(name) => {
                            let found = get_par(device, &name);
                            if found.is_none() {
                                warnings.push(format!("\"{name}\" is not a graphical parameter"));
                            }
                            entries.push((name, found.unwrap_or(ParValue::Null)));
                        }
                        None => {
                            warnings.push(format!(
                                "argument {} does not name a graphical parameter",
                                index + 1
                            ));
                            entries.push((String::new(), ParValue::Null));
                        }
                    }
                }
            }
        }
        Ok(())
    })?;
    let result = alloc(SexpType::List, entries.len())?;
    interp::heap().root(result);
    for (index, (_, value)) in entries.iter().enumerate() {
        values::set_elt(result, index, par_value_sexp(value)?);
    }
    let labels: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
    values::set_attr(result, symbols().names, string_vector(&labels)?)?;
    for warning in warnings {
        call.warning(warning)?;
    }
    Ok(result)
}

/// A parameter value, read out of the device before it becomes an R object.
enum ParValue {
    Null,
    Logical(Vec<i32>),
    Integer(Vec<i32>),
    Real(Vec<f64>),
    Text(String),
}

unsafe fn par_value_sexp(value: &ParValue) -> R<Sexp> {
    match value {
        ParValue::Null => Ok(nil()),
        ParValue::Logical(items) => values::logical_vector(items),
        ParValue::Integer(items) => values::integer_vector(items),
        ParValue::Real(items) => values::real_vector(items),
        ParValue::Text(text) => scalar_string(text),
    }
}

fn text(value: impl Into<String>) -> ParValue {
    ParValue::Text(value.into())
}

fn real(items: &[f64]) -> ParValue {
    ParValue::Real(items.to_vec())
}

fn logical(value: bool) -> ParValue {
    ParValue::Logical(vec![i32::from(value)])
}

fn line_type_name(code: u32) -> String {
    if let Some((name, _)) = LINE_TYPES.iter().find(|(_, value)| *value == code) {
        return (*name).to_owned();
    }
    let mut digits = String::new();
    let mut rest = code;
    while rest != 0 {
        digits
            .push(char::from_digit(rest & 0xF, 16).map_or('0', |digit| digit.to_ascii_uppercase()));
        rest >>= 4;
    }
    digits
}

/// The value of parameter `name`, or `None` when there is no such parameter.
fn get_par(device: &Device, name: &str) -> Option<ParValue> {
    let pars = &device.pars;
    let value = match name {
        "xlog" => logical(pars.xlog),
        "ylog" => logical(pars.ylog),
        "adj" => real(&[pars.adj]),
        "ann" => logical(pars.ann),
        // SAFETY: base graphics' state lives as long as its device.
        "ask" => logical(unsafe { engine::ask(device.dd) }),
        "bg" => text(colour_name(pars.bg)),
        "bty" => text(pars.bty.to_string()),
        "cex" => real(&[pars.cex]),
        "cex.axis" => real(&[pars.cex_axis]),
        "cex.lab" => real(&[pars.cex_lab]),
        "cex.main" => real(&[pars.cex_main]),
        "cex.sub" => real(&[pars.cex_sub]),
        "cin" => real(&device.char_inches()),
        "col" => text(colour_name(pars.col)),
        "col.axis" => text(colour_name(pars.col_axis)),
        "col.lab" => text(colour_name(pars.col_lab)),
        "col.main" => text(colour_name(pars.col_main)),
        "col.sub" => text(colour_name(pars.col_sub)),
        "cra" => real(
            &device
                .char_inches()
                .map(|inches| inches / device.unit_inches()),
        ),
        "crt" => real(&[pars.crt]),
        "csi" => real(&[device.line_inches()]),
        "cxy" => {
            let cin = device.char_inches();
            let pin = device.plot_size();
            let extent = device.user_extent();
            real(&[cin[0] / pin[0] * extent[0], cin[1] / pin[1] * extent[1]])
        }
        "din" => real(&device.size()),
        "err" => ParValue::Integer(vec![pars.err]),
        "family" => text(pars.family.clone()),
        "fg" => text(colour_name(pars.fg)),
        "fig" => real(&device.figure_region()),
        "fin" => real(&device.figure_size()),
        "font" => ParValue::Integer(vec![pars.font]),
        "font.axis" => ParValue::Integer(vec![pars.font_axis]),
        "font.lab" => ParValue::Integer(vec![pars.font_lab]),
        "font.main" => ParValue::Integer(vec![pars.font_main]),
        "font.sub" => ParValue::Integer(vec![pars.font_sub]),
        "lab" => ParValue::Integer(pars.lab.to_vec()),
        "las" => ParValue::Integer(vec![pars.las]),
        "lend" => text(["round", "butt", "square"][pars.lend.clamp(0, 2) as usize]),
        "lheight" => real(&[pars.lheight]),
        "ljoin" => text(["round", "mitre", "bevel"][pars.ljoin.clamp(0, 2) as usize]),
        "lmitre" => real(&[pars.lmitre]),
        "lty" => text(line_type_name(pars.lty)),
        "lwd" => real(&[pars.lwd]),
        "mai" => real(&device.margin_inches()),
        "mar" => {
            let lines = match pars.margins {
                Margins::Lines(lines) => lines,
                Margins::Inches(inches) => {
                    inches.map(|inches| inches / (pars.mex * device.line_inches()))
                }
            };
            real(&lines)
        }
        "mex" => real(&[pars.mex]),
        "mfrow" | "mfcol" => {
            ParValue::Integer(vec![pars.layout.rows as i32, pars.layout.columns as i32])
        }
        "mfg" => {
            let [row, column] = current_cell(&pars.layout);
            ParValue::Integer(vec![
                row as i32,
                column as i32,
                pars.layout.rows as i32,
                pars.layout.columns as i32,
            ])
        }
        "mgp" => real(&pars.mgp),
        "mkh" => real(&[pars.mkh]),
        "new" => logical(pars.new),
        "oma" => {
            let lines = match pars.outer {
                OuterMargins::Lines(lines) => lines,
                _ => device
                    .outer_inches()
                    .map(|inches| inches / (pars.mex * device.line_inches())),
            };
            real(&lines)
        }
        "omd" => real(&device.inner_region()),
        "omi" => real(&device.outer_inches()),
        "page" => logical(device.page()),
        "pch" => match &pars.pch {
            Pch::Code(code) => ParValue::Integer(vec![*code]),
            Pch::Text(symbol) => text(symbol.clone()),
        },
        "pin" => real(&device.plot_size()),
        "plt" => real(&device.plot_region()),
        "ps" => ParValue::Integer(vec![pars.ps]),
        "pty" => text(pars.pty.to_string()),
        "smo" => real(&[pars.smo]),
        "srt" => real(&[pars.srt]),
        "tck" => real(&[pars.tck]),
        "tcl" => real(&[pars.tcl]),
        "usr" => real(&pars.usr),
        "xaxp" => real(&pars.xaxp),
        "xaxs" => text(pars.xaxs.to_string()),
        "xaxt" => text(pars.xaxt.to_string()),
        "xpd" => ParValue::Logical(vec![pars.xpd]),
        "yaxp" => real(&pars.yaxp),
        "yaxs" => text(pars.yaxs.to_string()),
        "yaxt" => text(pars.yaxt.to_string()),
        "ylbias" => real(&[pars.ylbias]),
        _ => return None,
    };
    Some(value)
}

fn invalid_par(name: &str) -> interp::unwind::Unwind {
    error(format!(
        "invalid value specified for graphical parameter \"{name}\""
    ))
}

/// The real values of a parameter that must have exactly `count` of them.
unsafe fn par_reals(value: Sexp, name: &str, count: usize) -> R<Vec<f64>> {
    if !values::is_numeric_type(value.kind()) {
        return Err(invalid_par(name));
    }
    if length(value) != count {
        return Err(error(format!(
            "graphical parameter \"{name}\" has the wrong length"
        )));
    }
    let reals = coerce_vector(value, SexpType::Real)?;
    Ok(values::reals(reals).to_vec())
}

unsafe fn par_real(value: Sexp, name: &str) -> R<f64> {
    if length(value) == 0
        || !(values::is_numeric_type(value.kind()) || value.kind() == SexpType::String)
    {
        return Err(invalid_par(name));
    }
    let number = values::as_real_scalar(value);
    if number.is_finite() {
        Ok(number)
    } else {
        Err(invalid_par(name))
    }
}

unsafe fn par_positive(value: Sexp, name: &str) -> R<f64> {
    let number = par_real(value, name)?;
    if number > 0.0 {
        Ok(number)
    } else {
        Err(invalid_par(name))
    }
}

unsafe fn par_integer(value: Sexp, name: &str) -> R<i32> {
    let number = par_real(value, name)?;
    Ok(number as i32)
}

unsafe fn par_flag(value: Sexp, name: &str) -> R<bool> {
    match values::as_logical_scalar(value) {
        flag if length(value) == 0 || flag == NA_INTEGER => Err(invalid_par(name)),
        flag => Ok(flag == 1),
    }
}

/// A one-character style parameter that must be one of `allowed`.
unsafe fn par_style(value: Sexp, name: &str, allowed: &str) -> R<char> {
    let text = values::first_string(value).filter(|_| value.kind() == SexpType::String);
    match text.as_deref().and_then(|text| text.chars().next()) {
        Some(style) if allowed.contains(style) => Ok(style),
        _ => Err(invalid_par(name)),
    }
}

unsafe fn par_colour(value: Sexp, name: &str, background: Colour) -> R<Colour> {
    if length(value) == 0 {
        return Err(invalid_par(name));
    }
    let colour = colour_element(value, 0)?;
    // Colour 0 is the device background.
    let zero = match value.kind() {
        SexpType::String => values::string_at(value, 0).as_deref() == Some("0"),
        _ => interp::arith::real_at(value, 0) == 0.0,
    };
    Ok(if zero { background } else { colour })
}

unsafe fn par_line_type(value: Sexp) -> R<u32> {
    if length(value) == 0 {
        return Err(invalid_par("lty"));
    }
    if value.kind() == SexpType::String {
        let Some(text) = values::string_at(value, 0) else {
            return Err(invalid_par("lty"));
        };
        if let Some((_, code)) = LINE_TYPES.iter().find(|(name, _)| *name == &*text) {
            return Ok(*code);
        }
        return parse_dash_pattern(&text).map_err(error);
    }
    let number = values::as_real_scalar(value);
    if !number.is_finite() || number < 0.0 {
        return Err(error("invalid line type"));
    }
    let index = number as usize;
    Ok(if index == 0 {
        LTY_BLANK
    } else {
        LINE_TYPES[(index - 1) % 6 + 1].1
    })
}

/// A line type given as hexadecimal dash and gap lengths, such as `"44"`.
fn parse_dash_pattern(text: &str) -> Result<u32, String> {
    if !matches!(text.len(), 2 | 4 | 6 | 8) {
        return Err("invalid line type: must be length 2, 4, 6 or 8".to_owned());
    }
    let mut code = 0u32;
    for (index, character) in text.chars().enumerate() {
        let digit = character
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit in 'color' or 'lty'".to_owned())?;
        if digit == 0 {
            return Err("invalid line type: zeroes are not allowed".to_owned());
        }
        code |= digit << (4 * index);
    }
    Ok(code)
}

unsafe fn par_line_style(value: Sexp, name: &str, names: [&str; 3]) -> R<i32> {
    if value.kind() == SexpType::String {
        let text = values::first_string(value);
        return names
            .iter()
            .position(|candidate| text.as_deref() == Some(*candidate))
            .map(|index| index as i32)
            .ok_or_else(|| invalid_par(name));
    }
    let number = par_integer(value, name)?;
    if (0..=2).contains(&number) {
        Ok(number)
    } else {
        Err(invalid_par(name))
    }
}

unsafe fn par_pch(value: Sexp) -> R<Pch> {
    if length(value) == 0 {
        return Err(invalid_par("pch"));
    }
    if value.kind() == SexpType::String {
        let text = values::string_at(value, 0).map_or_else(String::new, |text| text.into_owned());
        return Ok(Pch::Text(
            text.chars().next().map_or_else(String::new, String::from),
        ));
    }
    let number = values::as_real_scalar(value);
    Ok(Pch::Code(if number.is_nan() {
        NA_INTEGER
    } else {
        number as i32
    }))
}

fn four(items: &[f64]) -> [f64; 4] {
    [items[0], items[1], items[2], items[3]]
}

/// Sets parameter `name`, which [`get_par`] knows and is not read-only.
unsafe fn set_par(
    device: &mut Device,
    name: &str,
    value: Sexp,
    warnings: &mut Vec<String>,
) -> R<()> {
    let background = device.pars.bg;
    let dd = device.dd;
    let pars = &mut device.pars;
    match name {
        "xlog" => pars.xlog = par_flag(value, name)?,
        "ylog" => pars.ylog = par_flag(value, name)?,
        "adj" => pars.adj = par_real(value, name)?,
        "ann" => pars.ann = par_flag(value, name)?,
        "ask" => engine::set_ask(dd, par_flag(value, name)?),
        "bg" => {
            pars.bg = par_colour(value, name, background)?;
            pars.new = false;
        }
        "bty" => pars.bty = par_style(value, name, "ol7cu]n")?,
        "cex" => pars.cex = par_positive(value, name)?,
        "cex.axis" => pars.cex_axis = par_positive(value, name)?,
        "cex.lab" => pars.cex_lab = par_positive(value, name)?,
        "cex.main" => pars.cex_main = par_positive(value, name)?,
        "cex.sub" => pars.cex_sub = par_positive(value, name)?,
        "col" => pars.col = par_colour(value, name, background)?,
        "col.axis" => pars.col_axis = par_colour(value, name, background)?,
        "col.lab" => pars.col_lab = par_colour(value, name, background)?,
        "col.main" => pars.col_main = par_colour(value, name, background)?,
        "col.sub" => pars.col_sub = par_colour(value, name, background)?,
        "crt" => pars.crt = par_real(value, name)?,
        "err" => pars.err = par_integer(value, name)?,
        "family" => {
            let family = values::first_string(value).filter(|_| value.kind() == SexpType::String);
            pars.family = family.ok_or_else(|| invalid_par(name))?.into_owned();
        }
        // The foreground colour is also the drawing colour.
        "fg" => {
            pars.fg = par_colour(value, name, background)?;
            pars.col = pars.fg;
        }
        "fig" => {
            let region = four(&par_reals(value, name, 4)?);
            if !(region[0] < region[1] && region[2] < region[3]) {
                return Err(invalid_par(name));
            }
            pars.figure_region = FigureRegion::Fraction(region);
            pars.layout = Layout::grid(1, 1, false);
        }
        "fin" => {
            let size = par_reals(value, name, 2)?;
            if size.iter().any(|size| size.is_nan() || *size <= 0.0) {
                return Err(invalid_par(name));
            }
            pars.figure_region = FigureRegion::Size([size[0], size[1]]);
        }
        "font" => pars.font = par_font(value, name)?,
        "font.axis" => pars.font_axis = par_font(value, name)?,
        "font.lab" => pars.font_lab = par_font(value, name)?,
        "font.main" => pars.font_main = par_font(value, name)?,
        "font.sub" => pars.font_sub = par_font(value, name)?,
        "lab" => {
            let lab = par_reals(value, name, 3)?;
            if lab.iter().any(|count| count.is_nan() || *count < 0.0) {
                return Err(invalid_par(name));
            }
            pars.lab = [lab[0] as i32, lab[1] as i32, lab[2] as i32];
        }
        "las" => {
            let las = par_integer(value, name)?;
            if !(0..=3).contains(&las) {
                return Err(invalid_par(name));
            }
            pars.las = las;
        }
        "lend" => pars.lend = par_line_style(value, name, ["round", "butt", "square"])?,
        "lheight" => pars.lheight = par_positive(value, name)?,
        "ljoin" => pars.ljoin = par_line_style(value, name, ["round", "mitre", "bevel"])?,
        "lmitre" => {
            let mitre = par_real(value, name)?;
            if mitre < 1.0 {
                return Err(invalid_par(name));
            }
            pars.lmitre = mitre;
        }
        "lty" => pars.lty = par_line_type(value)?,
        "lwd" => {
            let width = par_real(value, name)?;
            if width < 0.0 {
                return Err(invalid_par(name));
            }
            pars.lwd = width;
        }
        "mai" => {
            pars.margins = Margins::Inches(four(&non_negative(par_reals(value, name, 4)?, name)?));
            pars.plot_region = PlotRegion::Margins;
        }
        "mar" => {
            pars.margins = Margins::Lines(four(&non_negative(par_reals(value, name, 4)?, name)?));
            pars.plot_region = PlotRegion::Margins;
        }
        "mex" => pars.mex = par_positive(value, name)?,
        "mfrow" | "mfcol" => {
            let shape = par_reals(value, name, 2)?;
            if shape.iter().any(|count| count.is_nan() || *count < 1.0) {
                return Err(invalid_par(name));
            }
            let (rows, columns) = (shape[0] as usize, shape[1] as usize);
            pars.layout = Layout::grid(rows, columns, name == "mfcol");
            pars.figure_region = FigureRegion::Layout;
            pars.cex = layout_cex(rows, columns);
        }
        "mfg" => {
            let count = length(value);
            if count != 2 && count != 4 {
                return Err(error("parameter \"mfg\" has the wrong length"));
            }
            let cell = par_reals(value, name, count)?;
            let layout = &mut pars.layout;
            let (row, column) = (cell[0] as usize, cell[1] as usize);
            if count == 4 && (cell[2] as usize != layout.rows || cell[3] as usize != layout.columns)
            {
                return Err(error(
                    "value of 'nr' in \"mfg\" is wrong and will be ignored",
                ));
            }
            if row < 1 || row > layout.rows || column < 1 || column > layout.columns {
                return Err(invalid_par(name));
            }
            layout.current = layout.cells[(row - 1) * layout.columns + column - 1];
            pars.new = true;
        }
        "mgp" => {
            pars.mgp = {
                let mgp = par_reals(value, name, 3)?;
                [mgp[0], mgp[1], mgp[2]]
            }
        }
        "mkh" => pars.mkh = par_positive(value, name)?,
        "new" => {
            let new = par_flag(value, name)?;
            if new && !device.started {
                warnings.push("calling par(new=TRUE) with no plot".to_owned());
            } else {
                pars.new = new;
            }
        }
        "oma" => {
            pars.outer = OuterMargins::Lines(four(&non_negative(par_reals(value, name, 4)?, name)?))
        }
        "omi" => {
            pars.outer =
                OuterMargins::Inches(four(&non_negative(par_reals(value, name, 4)?, name)?))
        }
        "omd" => {
            let region = four(&par_reals(value, name, 4)?);
            if !(region[0] < region[1] && region[2] < region[3]) {
                return Err(invalid_par(name));
            }
            pars.outer = OuterMargins::Inner(region);
        }
        "pch" => pars.pch = par_pch(value)?,
        "pin" => {
            let size = par_reals(value, name, 2)?;
            if size.iter().any(|size| size.is_nan() || *size <= 0.0) {
                return Err(invalid_par(name));
            }
            pars.plot_region = PlotRegion::Size([size[0], size[1]]);
        }
        "plt" => {
            let region = four(&par_reals(value, name, 4)?);
            if !(region[0] < region[1] && region[2] < region[3]) {
                return Err(invalid_par(name));
            }
            pars.plot_region = PlotRegion::Fraction(region);
        }
        "ps" => pars.ps = par_positive(value, name)? as i32,
        "pty" => pars.pty = par_style(value, name, "ms")?,
        "smo" => pars.smo = par_real(value, name)?,
        "srt" => pars.srt = par_real(value, name)?,
        "tck" => {
            pars.tck = if length(value) == 1 && values::as_real_scalar(value).is_nan() {
                values::na_real()
            } else {
                par_real(value, name)?
            };
        }
        "tcl" => pars.tcl = par_real(value, name)?,
        "usr" => {
            let usr = four(&par_reals(value, name, 4)?);
            if usr.iter().any(|limit| !limit.is_finite()) {
                return Err(invalid_par(name));
            }
            pars.usr = usr;
            // The ticks are pretty values over the new limits in data units, as GNU R's
            // `GSetupAxis` takes them, unsorted and linear even on a log axis.
            let mut ticks = |limits: [f64; 2], log: bool, intervals: i32| -> R<[f64; 3]> {
                let [mut low, mut high] = if log {
                    limits.map(|end| 10f64.powf(end))
                } else {
                    limits
                };
                let mut count = intervals;
                engine::pretty_axis(&mut low, &mut high, &mut count, warnings)?;
                Ok([low, high, f64::from(count)])
            };
            pars.xaxp = ticks([usr[0], usr[1]], pars.xlog, pars.lab[0])?;
            pars.yaxp = ticks([usr[2], usr[3]], pars.ylog, pars.lab[1])?;
        }
        "xaxp" => pars.xaxp = three(&par_reals(value, name, 3)?),
        "yaxp" => pars.yaxp = three(&par_reals(value, name, 3)?),
        "xaxs" => pars.xaxs = par_style(value, name, "rised")?,
        "yaxs" => pars.yaxs = par_style(value, name, "rised")?,
        "xaxt" => pars.xaxt = par_style(value, name, "sltn")?,
        "yaxt" => pars.yaxt = par_style(value, name, "sltn")?,
        "xpd" => {
            if length(value) == 0 {
                return Err(invalid_par(name));
            }
            let flag = values::as_logical_scalar(value);
            pars.xpd = if flag == NA_INTEGER {
                NA_INTEGER
            } else {
                i32::from(flag != 0)
            };
        }
        "ylbias" => pars.ylbias = par_real(value, name)?,
        _ => {}
    }
    // Setting a region lays the page out again, which picks up the current `cex` and `pty`
    // as `plot.new` does.
    if REGION_PARS.contains(&name) {
        pars.margin_cex = pars.cex;
        pars.square = pars.pty == 's';
    }
    if name == "usr" {
        device.pars.window = device.plot_region();
    }
    Ok(())
}

const REGION_PARS: [&str; 13] = [
    "fig", "fin", "mai", "mar", "mex", "mfcol", "mfg", "mfrow", "oma", "omd", "omi", "pin", "plt",
];

fn three(items: &[f64]) -> [f64; 3] {
    [items[0], items[1], items[2]]
}

fn non_negative(items: Vec<f64>, name: &str) -> R<Vec<f64>> {
    if items.iter().all(|item| *item >= 0.0) {
        Ok(items)
    } else {
        Err(invalid_par(name))
    }
}

unsafe fn par_font(value: Sexp, name: &str) -> R<i32> {
    let font = par_integer(value, name)?;
    if font >= 1 {
        Ok(font)
    } else {
        Err(invalid_par(name))
    }
}

// graphics: the plot window.

/// `plot.new()`: moves to the next figure unless `par(new = TRUE)`, and resets the user
/// coordinates to the unit square.
unsafe fn do_plot_new(call: &NativeCall<'_>) -> R<Sexp> {
    let dd = engine::current_device()?;
    // A replay of the display list calls with no call, and must neither empty nor extend it.
    let recording = call.call != nil() && (*dd).record_graphics != 0;
    let state = base_state(dd)?;
    // A new page starts when the last figure of the layout is done, or on the first plot.
    let layout = &(*state).pars.layout;
    if !(*state).started || (!(*state).pars.new && layout.current == layout.figures) {
        if recording {
            engine::init_display_list(dd)?;
        }
        let mut gc = GEContext::new();
        gc.fill = (*state).pars.bg as c_int;
        engine::new_page(&gc, dd)?;
    }
    // Marking the device dirty keeps grid's first drawing from starting a page of its own.
    engine::dirty_device(dd);
    let device = &mut *state;
    {
        // Over a plot kept with `par(new = TRUE)`, the regions stay as they were laid out,
        // even when `cex` or `pty` changed since.
        device.clip = None;
        if !device.pars.new || !device.started {
            let pars = &mut device.pars;
            pars.layout.current = pars.layout.current % pars.layout.figures + 1;
            pars.margin_cex = pars.cex;
            pars.square = pars.pty == 's';
        }
        device.started = true;
        let inner = device.inner_size();
        if !(inner[0] > 0.0 && inner[1] > 0.0) {
            return Err(error("outer margins too large (figure region too large)"));
        }
        let figure = device.figure_size();
        if !(figure[0] > 0.0 && figure[1] > 0.0) {
            return Err(error("figure region too large"));
        }
        let plot = device.plot_region();
        if !(plot[0] < plot[1] && plot[2] < plot[3]) {
            return Err(error("figure margins too large"));
        }
        let tolerance = 1e-6;
        if plot[0] < -tolerance
            || plot[1] > 1.0 + tolerance
            || plot[2] < -tolerance
            || plot[3] > 1.0 + tolerance
        {
            return Err(error("plot region too large"));
        }
        let window = device.plot_region();
        let pars = &mut device.pars;
        pars.xlog = false;
        pars.ylog = false;
        let lab = pars.lab;
        // The unit square is never too small for pretty ticks, so nothing warns.
        let mut warnings = Vec::new();
        let (x, xaxp) = scale_axis([0.0, 1.0], pars.xaxs, false, lab[0], 1, &mut warnings)?;
        let (y, yaxp) = scale_axis([0.0, 1.0], pars.yaxs, false, lab[1], 2, &mut warnings)?;
        debug_assert!(warnings.is_empty());
        pars.usr = [x[0], x[1], y[0], y[1]];
        pars.window = window;
        pars.xaxp = xaxp;
        pars.yaxp = yaxp;
    }
    engine::record_call(call.foreign, dd)?;
    Ok(nil())
}

/// The value of inline parameter `name` among a call's tagged arguments. A `NULL` value, as
/// in `plot.window(yaxs = pars$yaxs)` with no such element, leaves the parameter alone.
unsafe fn inline_par(call: &NativeCall<'_>, name: &str) -> Option<Sexp> {
    call.args
        .iter()
        .find(|arg| arg.tag.kind() == SexpType::Symbol && values::symbol_name(arg.tag) == name)
        .map(|arg| arg.value)
        .filter(|value| *value != nil())
}

unsafe fn inline_style(call: &NativeCall<'_>, name: &str, default: char) -> R<char> {
    match inline_par(call, name) {
        Some(value) => par_style(value, name, "rised"),
        None => Ok(default),
    }
}

/// `plot.window(xlim, ylim, log, asp, ...)`: the user coordinates for the data limits, with
/// the axis styles and tick counts the call or `par` gives.
unsafe fn do_plot_window(call: &NativeCall<'_>) -> R<Sexp> {
    let limits = |index: usize, name: &str| -> R<[f64; 2]> {
        let value = call.arg(index);
        if !values::is_numeric_type(value.kind()) || length(value) != 2 {
            return Err(error(format!("invalid '{name}' value")));
        }
        if value.kind() == SexpType::Integer {
            let ints = values::ints(value);
            if ints.contains(&NA_INTEGER) {
                return Err(error(format!("NAs not allowed in '{name}'")));
            }
            return Ok([f64::from(ints[0]), f64::from(ints[1])]);
        }
        let reals = coerce_vector(value, SexpType::Real)?;
        let reals = [values::reals(reals)[0], values::reals(reals)[1]];
        if reals.iter().all(|limit| limit.is_finite()) {
            Ok(reals)
        } else {
            Err(error(format!("need finite '{name}' values")))
        }
    };
    let xlim = limits(0, "xlim")?;
    let ylim = limits(1, "ylim")?;
    let log = values::first_string(call.arg(2)).map_or_else(String::new, |log| log.into_owned());
    let (mut xlog, mut ylog) = (false, false);
    for character in log.chars() {
        match character {
            'x' => xlog = true,
            'y' => ylog = true,
            _ => return Err(error(format!("invalid \"log={log}\" specification"))),
        }
    }
    if (xlog && xlim.iter().any(|limit| *limit < 0.0))
        || (ylog && ylim.iter().any(|limit| *limit < 0.0))
    {
        return Err(error("Logarithmic axis must have positive limits"));
    }
    let asp = values::as_real_scalar(call.arg(3));
    let lab = match inline_par(call, "lab") {
        Some(value) => {
            let lab = par_reals(value, "lab", 3)?;
            Some([lab[0] as i32, lab[1] as i32])
        }
        None => None,
    };
    let xaxs_inline = inline_par(call, "xaxs").is_some();
    let yaxs_inline = inline_par(call, "yaxs").is_some();
    let (xaxs, yaxs) = with_device(|device| Ok((device.pars.xaxs, device.pars.yaxs)))?;
    let xaxs = if xaxs_inline {
        inline_style(call, "xaxs", xaxs)?
    } else {
        xaxs
    };
    let yaxs = if yaxs_inline {
        inline_style(call, "yaxs", yaxs)?
    } else {
        yaxs
    };
    let mut warnings = Vec::new();
    with_device(|device| {
        let lab = lab.unwrap_or([device.pars.lab[0], device.pars.lab[1]]);
        let (mut x, mut y) = (xlim, ylim);
        // A log axis ignores `asp`. Otherwise the limits widen about their centres until a
        // unit spans `asp` times as far up as across.
        if asp.is_finite() && asp > 0.0 && !xlog && !ylog {
            let pin = device.plot_size();
            let x_delta = (x[1] - x[0]).abs() / asp;
            let y_delta = (y[1] - y[0]).abs();
            let (mut x_add, mut y_add) = if x_delta == 0.0 && y_delta == 0.0 {
                // Equal limits spread as an equal axis does in `scale_axis`.
                let add = if x[0] == 0.0 { 1.0 } else { 0.4 } * asp;
                (add * asp, add)
            } else {
                let scale = (pin[0] / x_delta).min(pin[1] / y_delta);
                (
                    0.5 * (pin[0] / scale - x_delta) * asp,
                    0.5 * (pin[1] / scale - y_delta),
                )
            };
            if x[1] < x[0] {
                x_add = -x_add;
            }
            if y[1] < y[0] {
                y_add = -y_add;
            }
            x = [x[0] - x_add, x[1] + x_add];
            y = [y[0] - y_add, y[1] + y_add];
        }
        let window = device.plot_region();
        let pars = &mut device.pars;
        pars.xlog = xlog;
        pars.ylog = ylog;
        // The x axis is set before the y axis is scaled, so an error there leaves it set.
        let (x, xaxp) = scale_axis(x, xaxs, xlog, lab[0], 1, &mut warnings)?;
        [pars.usr[0], pars.usr[1]] = x;
        pars.xaxp = xaxp;
        let (y, yaxp) = scale_axis(y, yaxs, ylog, lab[1], 2, &mut warnings)?;
        [pars.usr[2], pars.usr[3]] = y;
        pars.yaxp = yaxp;
        pars.window = window;
        Ok(())
    })?;
    for warning in warnings {
        call.warning(warning)?;
    }
    Ok(nil())
}

/// GNU R's `GScale`: the user limits of an axis over the data `limits` (in decades on a log
/// axis) and its `par("xaxp")`. `axis` (1 for x, 2 for y) names the axis in warnings.
fn scale_axis(
    limits: [f64; 2],
    style: char,
    log: bool,
    intervals: i32,
    axis: i32,
    warnings: &mut Vec<String>,
) -> R<([f64; 2], [f64; 3])> {
    let [mut low, mut high] = if log { limits.map(f64::log10) } else { limits };
    if !low.is_finite() || !high.is_finite() {
        warnings.push(format!(
            "nonfinite axis={axis} limits [GScale({},{},..); log={}] -- corrected now",
            interp::format::format_g(low),
            interp::format::format_g(high),
            if log { "TRUE" } else { "F" },
        ));
        // A log axis is corrected to the decades of the smallest subnormal and just below
        // the largest double.
        let corrected = |end: f64| match (end.is_finite(), log) {
            (true, _) => end,
            (false, true) if end < 0.0 => -320.0,
            (false, true) => 308.254715559,
            (false, false) => 0.45 * f64::MAX.copysign(end),
        };
        low = corrected(low);
        high = corrected(high);
    }
    let mut magnitude = low.abs().max(high.abs());
    if magnitude == 0.0 {
        low = -1.0;
        high = 1.0;
    } else if (high - low).abs() < small_range(magnitude) {
        magnitude *= if low == high { 0.4 } else { 1e-2 };
        low -= magnitude;
        high += magnitude;
    }
    match style {
        'r' => {
            // A range over 100 may overflow, so each end's share is taken apart.
            let extension = if magnitude > 100.0 {
                0.04 * high - 0.04 * low
            } else {
                0.04 * (high - low)
            };
            if log {
                low -= extension;
                high += extension;
            } else {
                let bounded = |end: f64| {
                    if end.is_finite() {
                        end
                    } else {
                        f64::MAX.copysign(end)
                    }
                };
                low = bounded(low - extension);
                high = bounded(high + extension);
            }
        }
        'i' => {}
        _ => return Err(error(format!("axis style \"{style}\" unimplemented"))),
    }
    // A log axis keeps its upper end 1% below the largest double, and a lower end that
    // underflows to zero is pulled up to 1% above the smallest normal double.
    if log {
        if 10f64.powf(low) == 0.0 {
            low = (1.01 * f64::MIN_POSITIVE).log10();
        }
        if high >= 308.25035 {
            high = (0.99 * f64::MAX).log10();
        }
    }
    let axp = axis_parameters([low, high], intervals, log, axis, warnings)?;
    Ok(([low, high], axp))
}

/// GNU R's `GAxisPars`: `par("xaxp")` for an axis spanning `limits` (in decades on a log axis),
/// in their direction. A range too small for pretty ticks gets one interval just inside it, with
/// a warning unless `axis` is 0.
pub fn axis_parameters(
    limits: [f64; 2],
    intervals: i32,
    log: bool,
    axis: i32,
    warnings: &mut Vec<String>,
) -> R<[f64; 3]> {
    let reversed = limits[0] > limits[1];
    let [original_low, original_high] = if reversed {
        [limits[1], limits[0]]
    } else {
        limits
    };
    let (mut low, mut high, mut count) = (original_low, original_high, intervals);
    if log {
        if high > 308.0 {
            high = 308.0;
            low = low.min(high);
        }
        if low < -307.0 {
            low = -307.0;
            high = high.max(low);
        }
        low = 10f64.powf(low);
        high = 10f64.powf(high);
        log_pretty(&mut low, &mut high, &mut count, warnings)?;
    } else {
        engine::pretty_axis(&mut low, &mut high, &mut count, warnings)?;
    }
    let magnitude = high.abs().max(low.abs());
    if (high - low).abs() <= small_range(magnitude) {
        if axis != 0 {
            warnings.push(format!(
                "axis({axis}, *): range of values ({:>5}) is small wrt |M| = {:>7} --> not pretty()",
                interp::format::c_general((high - low).abs(), 2, false),
                interp::format::c_general(magnitude, 2, false),
            ));
        }
        let margin = 0.005 * (original_high - original_low);
        low = original_low + margin;
        high = original_high - margin;
        if log {
            low = 10f64.powf(low);
            high = 10f64.powf(high);
        }
        count = 1;
    }
    Ok(if reversed {
        [high, low, f64::from(count)]
    } else {
        [low, high, f64::from(count)]
    })
}

/// A range at most this far apart is too small to scale or tick around `magnitude`: 16 rounding
/// steps, computed so that neither factor overflows or underflows first.
fn small_range(magnitude: f64) -> f64 {
    let tolerance = if magnitude > 1.0 {
        (magnitude * f64::EPSILON) * 16.0
    } else {
        (magnitude * 16.0) * f64::EPSILON
    };
    if tolerance == 0.0 {
        f64::MIN_POSITIVE
    } else {
        tolerance
    }
}

/// GNU R's `GLPretty`: the decades a log axis over `[low, high]` (not logged) ticks, with the tick
/// code of `par("xaxp")` (1 for powers of ten, 2 for 1 and 5 times them, 3 for 1, 2 and 5 times
/// them), or pretty linear ticks with a negative count when the range spans too few decades.
fn log_pretty(low: &mut f64, high: &mut f64, count: &mut i32, warnings: &mut Vec<String>) -> R<()> {
    let (log_low, log_high) = (low.log10(), high.log10());
    let mut first = log_low.ceil();
    let mut last = log_high.floor();
    if last <= first && *high / *low > 10.0 {
        first = (log_low - 0.5).ceil();
        last = (log_high + 0.5).floor();
    }
    if last <= first {
        engine::pretty_axis(low, high, count, warnings)?;
        *count = -*count;
    } else {
        *low = 10f64.powf(first);
        *high = 10f64.powf(last);
        let decades = last - first;
        *count = if decades <= 2.0 {
            3
        } else if decades <= 3.0 {
            2
        } else {
            1
        };
    }
    Ok(())
}

/// `layout(rows, columns, matrix, figures, widths, heights, cm.widths, cm.heights, respect,
/// respect.matrix)`.
unsafe fn do_layout(call: &NativeCall<'_>) -> R<Sexp> {
    let rows = values::as_integer_scalar(call.arg(0));
    let columns = values::as_integer_scalar(call.arg(1));
    if rows < 1 || columns < 1 || rows == NA_INTEGER || columns == NA_INTEGER {
        return Err(error("invalid layout"));
    }
    let (rows, columns) = (rows as usize, columns as usize);
    let matrix = coerce_vector(call.arg(2), SexpType::Integer)?;
    let figures = values::as_integer_scalar(call.arg(3)).max(1) as usize;
    let cells_by_column = values::ints(matrix);
    if cells_by_column.len() != rows * columns {
        return Err(error("invalid layout"));
    }
    let cells: Vec<usize> = (0..rows * columns)
        .map(|cell| {
            let (row, column) = (cell / columns, cell % columns);
            cells_by_column[column * rows + row].max(0) as usize
        })
        .collect();
    let sizes = |index: usize, count: usize| -> R<Vec<f64>> {
        let reals = coerce_vector(call.arg(index), SexpType::Real)?;
        let reals = values::reals(reals);
        Ok((0..count)
            .map(|item| reals.get(item).copied().unwrap_or(1.0))
            .collect())
    };
    let flags = |index: usize, count: usize| -> R<Vec<bool>> {
        let mut flags = vec![false; count];
        let value = call.arg(index);
        if value != nil() {
            let indices = coerce_vector(value, SexpType::Integer)?;
            for &item in values::ints(indices) {
                if item >= 1 && (item as usize) <= count {
                    flags[item as usize - 1] = true;
                }
            }
        }
        Ok(flags)
    };
    let layout = Layout {
        rows,
        columns,
        cells,
        figures,
        widths: sizes(4, columns)?,
        heights: sizes(5, rows)?,
        cm_widths: flags(6, columns)?,
        cm_heights: flags(7, rows)?,
        respect: values::as_integer_scalar(call.arg(8)) != 0,
        current: figures,
    };
    with_device(|device| {
        let pars = &mut device.pars;
        pars.layout = layout;
        pars.figure_region = FigureRegion::Layout;
        pars.cex = layout_cex(rows, columns);
        pars.margin_cex = pars.cex;
        pars.square = pars.pty == 's';
        Ok(())
    })?;
    Ok(nil())
}

/// `axis(side, at, labels, ...)`: the tick positions, `at` or those `par("xaxp")` or
/// `par("yaxp")` gives.
unsafe fn do_axis(call: &NativeCall<'_>) -> R<Sexp> {
    let side = values::as_integer_scalar(call.arg(0));
    if !(1..=4).contains(&side) {
        return Err(error(format!("invalid axis number {side}")));
    }
    let at = call.arg(1);
    let labels = call.arg(2);
    let ticks = with_plot(|device| {
        let pars = &device.pars;
        let horizontal = side % 2 == 1;
        let (axp, usr, log, intervals) = if horizontal {
            (
                pars.xaxp,
                [pars.usr[0], pars.usr[1]],
                pars.xlog,
                pars.lab[0],
            )
        } else {
            (
                pars.yaxp,
                [pars.usr[2], pars.usr[3]],
                pars.ylog,
                pars.lab[1],
            )
        };
        let usr = if log {
            usr.map(|limit| 10f64.powf(limit))
        } else {
            usr
        };
        Ok(at_vector(axp, usr, intervals, log))
    })?;
    let result = if at == nil() {
        values::real_vector(&ticks)?
    } else {
        coerce_vector(at, SexpType::Real)?
    };
    // GNU R's `C_axis` coerces a call to an expression vector, which holds the call whole.
    let label_count = if labels.kind() == SexpType::Language {
        1
    } else {
        length(labels)
    };
    let logical_labels = matches!(labels.kind(), SexpType::Logical | SexpType::Nil);
    if !logical_labels && label_count != length(result) {
        return Err(error(format!(
            "'at' and 'labels' lengths differ, {} != {label_count}",
            length(result)
        )));
    }
    // GNU R's `C_axis` returns `NULL` for an axis that `xaxt` or `yaxt` suppresses.
    if draw_axis(call, side, values::reals(result))? {
        Ok(result)
    } else {
        Ok(nil())
    }
}

// graphics: text metrics and coordinate conversion.

// The metrics below are extracted and reformatted from Adobe's Core 14 AFM files
// (Helvetica.afm, Helvetica-Bold.afm), Copyright (c) 1985, 1987, 1989, 1990, 1997 Adobe Systems
// Incorporated. All Rights Reserved.
// Adobe's terms for those files are in THIRD_PARTY_NOTICES at the repository root.

/// The widths of the printable ASCII characters in Helvetica, in thousandths of the font
/// size, from Adobe's published font metrics. Other characters get the width of a digit.
const HELVETICA_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 222, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667,
    611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667,
    667, 611, 278, 278, 278, 469, 556, 222, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500,
    222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

/// The same widths in Helvetica-Bold. The oblique faces share the widths of their upright ones.
const HELVETICA_BOLD_WIDTHS: [u16; 95] = [
    278, 333, 474, 556, 556, 889, 722, 278, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611, 975, 722, 722, 722, 722, 667,
    611, 778, 722, 278, 556, 722, 611, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667,
    667, 611, 333, 278, 333, 584, 556, 278, 556, 611, 556, 611, 556, 333, 611, 611, 278, 278, 556,
    278, 889, 611, 611, 611, 611, 389, 556, 333, 611, 556, 778, 556, 556, 500, 389, 280, 389, 584,
];

/// The kerning pairs of Helvetica and Helvetica-Bold between printable ASCII characters, in
/// thousandths of the font size and sorted by pair, from the same font metrics. GNU R's pdf and
/// PostScript devices apply them to string widths.
const HELVETICA_KERNING: [(u8, u8, i16); 215] = [
    (32, 84, -50),
    (32, 86, -50),
    (32, 87, -40),
    (32, 89, -90),
    (32, 96, -60),
    (39, 32, -70),
    (39, 39, -57),
    (39, 100, -50),
    (39, 114, -50),
    (39, 115, -50),
    (44, 39, -100),
    (46, 32, -60),
    (46, 39, -100),
    (58, 32, -50),
    (59, 32, -50),
    (65, 67, -30),
    (65, 71, -30),
    (65, 79, -30),
    (65, 81, -30),
    (65, 84, -120),
    (65, 85, -50),
    (65, 86, -70),
    (65, 87, -50),
    (65, 89, -100),
    (65, 117, -30),
    (65, 118, -40),
    (65, 119, -40),
    (65, 121, -40),
    (66, 44, -20),
    (66, 46, -20),
    (66, 85, -10),
    (67, 44, -30),
    (67, 46, -30),
    (68, 44, -70),
    (68, 46, -70),
    (68, 65, -40),
    (68, 86, -70),
    (68, 87, -40),
    (68, 89, -90),
    (70, 44, -150),
    (70, 46, -150),
    (70, 65, -80),
    (70, 97, -50),
    (70, 101, -30),
    (70, 111, -30),
    (70, 114, -45),
    (74, 44, -30),
    (74, 46, -30),
    (74, 65, -20),
    (74, 97, -20),
    (74, 117, -20),
    (75, 79, -50),
    (75, 101, -40),
    (75, 111, -40),
    (75, 117, -30),
    (75, 121, -50),
    (76, 39, -160),
    (76, 84, -110),
    (76, 86, -110),
    (76, 87, -70),
    (76, 89, -140),
    (76, 121, -30),
    (79, 44, -40),
    (79, 46, -40),
    (79, 65, -20),
    (79, 84, -40),
    (79, 86, -50),
    (79, 87, -30),
    (79, 88, -60),
    (79, 89, -70),
    (80, 44, -180),
    (80, 46, -180),
    (80, 65, -120),
    (80, 97, -40),
    (80, 101, -50),
    (80, 111, -50),
    (81, 85, -10),
    (82, 79, -20),
    (82, 84, -30),
    (82, 85, -40),
    (82, 86, -50),
    (82, 87, -30),
    (82, 89, -50),
    (83, 44, -20),
    (83, 46, -20),
    (84, 44, -120),
    (84, 45, -140),
    (84, 46, -120),
    (84, 58, -20),
    (84, 59, -20),
    (84, 65, -120),
    (84, 79, -40),
    (84, 97, -120),
    (84, 101, -120),
    (84, 111, -120),
    (84, 114, -120),
    (84, 117, -120),
    (84, 119, -120),
    (84, 121, -120),
    (85, 44, -40),
    (85, 46, -40),
    (85, 65, -40),
    (86, 44, -125),
    (86, 45, -80),
    (86, 46, -125),
    (86, 58, -40),
    (86, 59, -40),
    (86, 65, -80),
    (86, 71, -40),
    (86, 79, -40),
    (86, 97, -70),
    (86, 101, -80),
    (86, 111, -80),
    (86, 117, -70),
    (87, 44, -80),
    (87, 45, -40),
    (87, 46, -80),
    (87, 65, -50),
    (87, 79, -20),
    (87, 97, -40),
    (87, 101, -30),
    (87, 111, -30),
    (87, 117, -30),
    (87, 121, -20),
    (89, 44, -140),
    (89, 45, -140),
    (89, 46, -140),
    (89, 58, -60),
    (89, 59, -60),
    (89, 65, -110),
    (89, 79, -85),
    (89, 97, -140),
    (89, 101, -140),
    (89, 105, -20),
    (89, 111, -140),
    (89, 117, -110),
    (96, 96, -57),
    (97, 118, -20),
    (97, 119, -20),
    (97, 121, -30),
    (98, 44, -40),
    (98, 46, -40),
    (98, 98, -10),
    (98, 108, -20),
    (98, 117, -20),
    (98, 118, -20),
    (98, 121, -20),
    (99, 44, -15),
    (99, 107, -20),
    (101, 44, -15),
    (101, 46, -15),
    (101, 118, -30),
    (101, 119, -20),
    (101, 120, -30),
    (101, 121, -20),
    (102, 39, 50),
    (102, 44, -30),
    (102, 46, -30),
    (102, 97, -30),
    (102, 101, -30),
    (102, 111, -30),
    (103, 114, -10),
    (104, 121, -30),
    (107, 101, -20),
    (107, 111, -20),
    (109, 117, -10),
    (109, 121, -15),
    (110, 117, -10),
    (110, 118, -20),
    (110, 121, -15),
    (111, 44, -40),
    (111, 46, -40),
    (111, 118, -15),
    (111, 119, -15),
    (111, 120, -30),
    (111, 121, -30),
    (112, 44, -35),
    (112, 46, -35),
    (112, 121, -30),
    (114, 44, -50),
    (114, 46, -50),
    (114, 58, 30),
    (114, 59, 30),
    (114, 97, -10),
    (114, 105, 15),
    (114, 107, 15),
    (114, 108, 15),
    (114, 109, 25),
    (114, 110, 25),
    (114, 112, 30),
    (114, 116, 40),
    (114, 117, 15),
    (114, 118, 30),
    (114, 121, 30),
    (115, 44, -15),
    (115, 46, -15),
    (115, 119, -30),
    (118, 44, -80),
    (118, 46, -80),
    (118, 97, -25),
    (118, 101, -25),
    (118, 111, -25),
    (119, 44, -60),
    (119, 46, -60),
    (119, 97, -15),
    (119, 101, -10),
    (119, 111, -10),
    (120, 101, -30),
    (121, 44, -100),
    (121, 46, -100),
    (121, 97, -20),
    (121, 101, -20),
    (121, 111, -20),
    (122, 101, -15),
    (122, 111, -15),
];

const HELVETICA_BOLD_KERNING: [(u8, u8, i16); 203] = [
    (32, 84, -100),
    (32, 86, -80),
    (32, 87, -80),
    (32, 89, -120),
    (32, 96, -60),
    (39, 32, -80),
    (39, 39, -46),
    (39, 100, -80),
    (39, 108, -20),
    (39, 114, -40),
    (39, 115, -60),
    (39, 118, -20),
    (44, 32, -40),
    (44, 39, -120),
    (46, 32, -40),
    (46, 39, -120),
    (58, 32, -40),
    (59, 32, -40),
    (65, 67, -40),
    (65, 71, -50),
    (65, 79, -40),
    (65, 81, -40),
    (65, 84, -90),
    (65, 85, -50),
    (65, 86, -80),
    (65, 87, -60),
    (65, 89, -110),
    (65, 117, -30),
    (65, 118, -40),
    (65, 119, -30),
    (65, 121, -30),
    (66, 65, -30),
    (66, 85, -10),
    (68, 44, -30),
    (68, 46, -30),
    (68, 65, -40),
    (68, 86, -40),
    (68, 87, -40),
    (68, 89, -70),
    (70, 44, -100),
    (70, 46, -100),
    (70, 65, -80),
    (70, 97, -20),
    (74, 44, -20),
    (74, 46, -20),
    (74, 65, -20),
    (74, 117, -20),
    (75, 79, -30),
    (75, 101, -15),
    (75, 111, -35),
    (75, 117, -30),
    (75, 121, -40),
    (76, 39, -140),
    (76, 84, -90),
    (76, 86, -110),
    (76, 87, -80),
    (76, 89, -120),
    (76, 121, -30),
    (79, 44, -40),
    (79, 46, -40),
    (79, 65, -50),
    (79, 84, -40),
    (79, 86, -50),
    (79, 87, -50),
    (79, 88, -50),
    (79, 89, -70),
    (80, 44, -120),
    (80, 46, -120),
    (80, 65, -100),
    (80, 97, -30),
    (80, 101, -30),
    (80, 111, -40),
    (81, 44, 20),
    (81, 46, 20),
    (81, 85, -10),
    (82, 79, -20),
    (82, 84, -20),
    (82, 85, -20),
    (82, 86, -50),
    (82, 87, -40),
    (82, 89, -50),
    (84, 44, -80),
    (84, 45, -120),
    (84, 46, -80),
    (84, 58, -40),
    (84, 59, -40),
    (84, 65, -90),
    (84, 79, -40),
    (84, 97, -80),
    (84, 101, -60),
    (84, 111, -80),
    (84, 114, -80),
    (84, 117, -90),
    (84, 119, -60),
    (84, 121, -60),
    (85, 44, -30),
    (85, 46, -30),
    (85, 65, -50),
    (86, 44, -120),
    (86, 45, -80),
    (86, 46, -120),
    (86, 58, -40),
    (86, 59, -40),
    (86, 65, -80),
    (86, 71, -50),
    (86, 79, -50),
    (86, 97, -60),
    (86, 101, -50),
    (86, 111, -90),
    (86, 117, -60),
    (87, 44, -80),
    (87, 45, -40),
    (87, 46, -80),
    (87, 58, -10),
    (87, 59, -10),
    (87, 65, -60),
    (87, 79, -20),
    (87, 97, -40),
    (87, 101, -35),
    (87, 111, -60),
    (87, 117, -45),
    (87, 121, -20),
    (89, 44, -100),
    (89, 46, -100),
    (89, 58, -50),
    (89, 59, -50),
    (89, 65, -110),
    (89, 79, -70),
    (89, 97, -90),
    (89, 101, -80),
    (89, 111, -100),
    (89, 117, -100),
    (96, 96, -46),
    (97, 103, -10),
    (97, 118, -15),
    (97, 119, -15),
    (97, 121, -20),
    (98, 108, -10),
    (98, 117, -20),
    (98, 118, -20),
    (98, 121, -20),
    (99, 104, -10),
    (99, 107, -20),
    (99, 108, -20),
    (99, 121, -10),
    (100, 100, -10),
    (100, 118, -15),
    (100, 119, -15),
    (100, 121, -15),
    (101, 44, 10),
    (101, 46, 20),
    (101, 118, -15),
    (101, 119, -15),
    (101, 120, -15),
    (101, 121, -15),
    (102, 39, 30),
    (102, 44, -10),
    (102, 46, -10),
    (102, 101, -10),
    (102, 111, -20),
    (103, 101, 10),
    (103, 103, -10),
    (104, 121, -20),
    (107, 111, -15),
    (108, 119, -15),
    (108, 121, -15),
    (109, 117, -20),
    (109, 121, -30),
    (110, 117, -10),
    (110, 118, -40),
    (110, 121, -20),
    (111, 118, -20),
    (111, 119, -15),
    (111, 120, -30),
    (111, 121, -20),
    (112, 121, -15),
    (114, 44, -60),
    (114, 45, -20),
    (114, 46, -60),
    (114, 99, -20),
    (114, 100, -20),
    (114, 103, -15),
    (114, 111, -20),
    (114, 113, -20),
    (114, 115, -15),
    (114, 116, 20),
    (114, 118, 10),
    (114, 121, 10),
    (115, 119, -15),
    (118, 44, -80),
    (118, 46, -80),
    (118, 97, -20),
    (118, 111, -30),
    (119, 44, -40),
    (119, 46, -40),
    (119, 111, -20),
    (120, 101, -10),
    (121, 44, -80),
    (121, 46, -80),
    (121, 97, -30),
    (121, 101, -10),
    (121, 111, -25),
    (122, 101, 10),
];

/// The width of one line of text in ems, in the face `font` (`par("font")` numbering: 2 and 4
/// are bold).
pub(crate) fn text_width_ems(line: &str, font: i32) -> f64 {
    if font == 5 {
        let total: i32 = line
            .chars()
            .map(|character| {
                let unicode = character as u32;
                i32::from(symbol_metrics(adobe_symbol_code(unicode).unwrap_or(unicode))[0])
            })
            .sum();
        return f64::from(total) / 1000.0;
    }
    let (widths, kerning): (&[u16; 95], &[(u8, u8, i16)]) = if font == 2 || font == 4 {
        (&HELVETICA_BOLD_WIDTHS, &HELVETICA_BOLD_KERNING)
    } else {
        (&HELVETICA_WIDTHS, &HELVETICA_KERNING)
    };
    let ascii = |character: char| {
        u8::try_from(character)
            .ok()
            .filter(|code| (32..127).contains(code))
    };
    let mut total = 0i32;
    let mut previous = None;
    for character in line.chars() {
        let code = ascii(character);
        total += code.map_or(556, |code| i32::from(widths[usize::from(code - 32)]));
        if let (Some(left), Some(right)) = (previous, code)
            && let Ok(found) = kerning.binary_search_by_key(&(left, right), |&(a, b, _)| (a, b))
        {
            total += i32::from(kerning[found].2);
        }
        previous = code;
    }
    f64::from(total) / 1000.0
}

// The metrics below are extracted and reformatted from Adobe's Core 14 AFM files (Symbol.afm),
// Copyright (c) 1985, 1987, 1989, 1990, 1997 Adobe Systems Incorporated. All Rights Reserved.
// Adobe's terms for those files are in THIRD_PARTY_NOTICES at the repository root.

/// The Symbol font's metrics for Adobe Symbol codes 32 to 255, in thousandths of the font
/// size, from GNU R's `afm/Symbol.afm`: the width, the top of the glyph above the baseline,
/// and how far it reaches below. Codes the font lacks are 0.
const SYMBOL_WIDTHS: [u16; 224] = [
    250, 333, 713, 500, 549, 833, 778, 439, 333, 333, 500, 549, 250, 549, 250, 278, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 278, 278, 549, 549, 549, 444, 549, 722, 667, 722, 612, 611,
    763, 603, 722, 333, 631, 722, 686, 889, 722, 722, 768, 741, 556, 592, 611, 690, 439, 768, 645,
    795, 611, 333, 863, 333, 658, 500, 500, 631, 549, 549, 494, 439, 521, 411, 603, 329, 603, 549,
    549, 576, 521, 549, 549, 521, 549, 603, 439, 576, 713, 686, 493, 686, 494, 480, 200, 480, 549,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 750, 620, 247, 549, 167, 713, 500, 753, 753, 753, 753, 1042, 987, 603, 987, 603, 400, 549,
    411, 549, 549, 713, 494, 460, 549, 549, 549, 549, 1000, 603, 1000, 658, 823, 686, 795, 987,
    768, 768, 823, 768, 768, 713, 713, 713, 713, 713, 713, 713, 768, 713, 790, 790, 890, 823, 549,
    250, 713, 603, 603, 1042, 987, 603, 987, 603, 494, 329, 790, 790, 786, 713, 384, 384, 384, 384,
    384, 384, 494, 494, 494, 494, 0, 329, 274, 686, 686, 686, 384, 384, 384, 384, 384, 384, 494,
    494, 494, 0,
];
const SYMBOL_ASCENTS: [i16; 224] = [
    0, 672, 705, 673, 707, 655, 661, 500, 673, 673, 551, 533, 104, 288, 95, 646, 685, 673, 685,
    685, 685, 690, 685, 673, 685, 685, 460, 460, 522, 390, 522, 686, 475, 673, 673, 673, 688, 673,
    673, 673, 673, 673, 689, 673, 688, 673, 673, 685, 673, 685, 673, 673, 673, 673, 500, 688, 673,
    684, 673, 674, 487, 674, 674, -75, 917, 500, 741, 499, 740, 502, 673, 499, 514, 503, 499, 501,
    739, 500, 507, 499, 487, 690, 499, 500, 500, 507, 583, 500, 766, 500, 756, 673, 707, 673, 307,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 685, 685, 735, 639, 677, 404, 686, 533, 550, 532, 548, 511, 511, 910, 511, 888, 685, 645,
    737, 639, 524, 404, 746, 473, 456, 549, 443, 394, 95, 1010, 276, 629, 658, 740, 734, 573, 673,
    675, 719, 509, 492, 470, 470, 540, 470, 470, 468, 555, 673, 718, 673, 675, 673, 751, 917, 310,
    288, 454, 477, 510, 513, 911, 508, 890, 745, 746, 670, 675, 673, 752, 926, 925, 926, 926, 925,
    926, 925, 935, 935, 935, 0, 746, 916, 920, 975, 921, 926, 925, 926, 926, 925, 926, 925, 935,
    935, 0,
];
const SYMBOL_DESCENTS: [i16; 224] = [
    0, 17, 0, 16, 0, 36, 18, 17, 191, 191, -134, 0, 152, -233, 17, 18, 14, 0, 0, 14, 0, 14, 14, 16,
    14, 18, 17, 152, 0, -141, 0, 17, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 18, 0, 0, 0, 8, 17, 0, 17, 0, 0,
    0, 0, 233, 0, 0, 0, 0, 155, 0, 155, 0, 125, -881, 18, 223, 231, 19, 19, 224, 225, 202, 17, 224,
    0, 17, 223, 16, 19, 19, 17, 230, 21, 19, 18, 18, 17, 224, 228, 225, 183, 293, 183, -203, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    12, 0, -459, 0, 12, -124, 193, 26, 36, 33, 36, 15, 15, 0, 15, 22, -385, 0, -459, 0, -8, -123,
    20, -113, -71, 25, -82, -135, 17, 120, -220, 16, 18, 53, 15, 211, 17, 15, 24, 0, 17, 0, 125,
    70, 0, 125, 0, 58, 0, 19, 17, 15, -293, 101, 38, -210, 0, 0, 0, 20, 15, -2, 20, 19, 0, 198, 20,
    15, -293, 108, 293, 85, 293, 80, 79, 80, 85, 85, 75, 85, 0, 198, 107, 88, 88, 87, 293, 85, 293,
    80, 79, 80, 85, 85, 75, 0,
];

/// The Symbol font's bounding box as ascent, descent and width, what a device reports for
/// character 0 in the symbol face.
pub(crate) const SYMBOL_BOX: [i16; 3] = [1010, 293, 1270];

/// The width, ascent and descent of the glyph with Adobe Symbol code `code` in the symbol
/// face (`font` 5), in thousandths of the font size. Plotmath measures a glyph by its code; a
/// string reaches the device as the Unicode characters the codes translate to.
pub(crate) fn symbol_metrics(code: u32) -> [i16; 3] {
    match usize::try_from(code)
        .ok()
        .and_then(|code| code.checked_sub(32))
    {
        Some(index) if index < SYMBOL_WIDTHS.len() => [
            SYMBOL_WIDTHS[index] as i16,
            SYMBOL_ASCENTS[index],
            SYMBOL_DESCENTS[index],
        ],
        _ => [0, 0, 0],
    }
}

/// One label of a text argument: lines of plain text, or a plotmath expression.
#[derive(Clone)]
enum Label {
    Lines(Vec<Line>),
    Math(Sexp),
}

impl Label {
    fn is_empty(&self) -> bool {
        matches!(self, Label::Lines(lines) if lines.is_empty())
    }

    /// The label as plain text, an expression by its deparsed source.
    unsafe fn text(&self) -> String {
        match self {
            Label::Lines(lines) => lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            Label::Math(expression) => interp::deparse::deparse_one_line(*expression),
        }
    }
}

/// One line of a text label: its text, and the string's own bytes when they are not that
/// text's UTF-8 (a Latin-1 string, or one that is not valid UTF-8).
#[derive(Clone)]
struct Line {
    text: String,
    bytes: Option<Vec<u8>>,
}

impl Line {
    fn plain(text: String) -> Line {
        Line { text, bytes: None }
    }

    /// The line as the engine takes it in face `font`. GNU R hands the symbol face a string's
    /// bytes unchanged, whatever its encoding, and the device reads them as Adobe Symbol codes.
    fn in_face(&self, font: i32) -> Cow<'_, str> {
        if font == 5 {
            let bytes = self.bytes.as_deref().unwrap_or(self.text.as_bytes());
            Cow::Owned(adobe_symbol_text(bytes))
        } else {
            Cow::Borrowed(&self.text)
        }
    }
}

/// The labels of a `strwidth`, `text`, `mtext`, `title` or `axis` argument: strings line by
/// line, other atomic values as text, and each element of an expression vector, or a lone
/// call or symbol, as plotmath.
unsafe fn labels_of(labels: Sexp) -> R<Vec<Label>> {
    match labels.kind() {
        SexpType::Nil => Ok(Vec::new()),
        SexpType::Expression => Ok((0..length(labels))
            .map(|index| Label::Math(values::list_elt(labels, index)))
            .collect()),
        SexpType::Language | SexpType::Symbol => Ok(vec![Label::Math(labels)]),
        _ => {
            let strings = if labels.kind() == SexpType::String {
                labels
            } else {
                coerce_vector(labels, SexpType::String)?
            };
            Ok((0..length(strings))
                .map(|index| {
                    let Some(text) = values::string_at(strings, index) else {
                        return Label::Lines(Vec::new());
                    };
                    let bytes = strings.element(index).bytes();
                    let bytes = values::find_byte(0, bytes).map_or(bytes, |end| &bytes[..end]);
                    let lines = text.split('\n');
                    if bytes == text.as_bytes() {
                        return Label::Lines(
                            lines.map(|line| Line::plain(line.to_owned())).collect(),
                        );
                    }
                    Label::Lines(
                        lines
                            .zip(bytes.split(|&byte| byte == b'\n'))
                            .map(|(line, raw)| Line {
                                text: line.to_owned(),
                                bytes: Some(raw.to_vec()),
                            })
                            .collect(),
                    )
                })
                .collect())
        }
    }
}

/// `strwidth` and `strheight`: `(s, units, cex, font, vfont, ...)`, with units 1 for user
/// coordinates, 2 for the figure and 3 for inches.
unsafe fn string_metric(call: &NativeCall<'_>, height: bool) -> R<Sexp> {
    let labels = labels_of(call.arg(0))?;
    let units = values::as_integer_scalar(call.arg(1));
    if !(1..=3).contains(&units) {
        return Err(error("invalid units"));
    }
    let cex_value = call.arg(2);
    let cex = if cex_value == nil() {
        values::na_real()
    } else {
        values::as_real_scalar(cex_value)
    };
    let font_value = call.arg(3);
    let font = if font_value == nil() {
        0
    } else {
        values::as_integer_scalar(font_value)
    };
    // As in GNU R, only user coordinates need a plot; figure units and inches measure against
    // the device's current layout.
    let sizes = with_device(|device| {
        if units == 1 && !device.started {
            return Err(error("plot.new has not been called yet"));
        }
        let pars = &device.pars;
        let font = if font >= 1 { font } else { pars.font };
        // The `cex` argument scales `par("cex")` rather than replacing it.
        let cex = pars.cex
            * if cex.is_finite() && cex > 0.0 {
                cex
            } else {
                1.0
            };
        let (plot_inches, figure_inches, user_range) = if height {
            (
                device.plot_size()[1],
                device.figure_size()[1],
                pars.usr[3] - pars.usr[2],
            )
        } else {
            (
                device.plot_size()[0],
                device.figure_size()[0],
                pars.usr[1] - pars.usr[0],
            )
        };
        let mut sizes = Vec::with_capacity(labels.len());
        for label in &labels {
            let inches = if height {
                label_height_inches(device, label, cex, font)?
            } else {
                label_inches(device, label, cex, font)?
            };
            sizes.push(match units {
                1 => inches / plot_inches * user_range,
                2 => inches / figure_inches,
                _ => inches,
            });
        }
        Ok(sizes)
    })?;
    values::real_vector(&sizes)
}

unsafe fn do_str_width(call: &NativeCall<'_>) -> R<Sexp> {
    string_metric(call, false)
}

unsafe fn do_str_height(call: &NativeCall<'_>) -> R<Sexp> {
    string_metric(call, true)
}

/// `grconvertX(x, from, to)` and `grconvertY`: the unit codes are positions in
/// `graphics:::.units`.
unsafe fn convert(call: &NativeCall<'_>, vertical: bool) -> R<Sexp> {
    let input = coerce_vector(call.arg(0), SexpType::Real)?;
    let from = values::as_integer_scalar(call.arg(1));
    let to = values::as_integer_scalar(call.arg(2));
    let known = [1, 2, 7, 8, 13, 14, 15, 16, 17];
    if !known.contains(&from) || !known.contains(&to) {
        return Err(error("invalid units"));
    }
    let points = values::reals(input).to_vec();
    let converted = with_device(|device| {
        Ok(points
            .iter()
            .map(|value| {
                let ndc = to_ndc(device, *value, from, vertical);
                from_ndc(device, ndc, to, vertical)
            })
            .collect::<Vec<f64>>())
    })?;
    values::real_vector(&converted)
}

unsafe fn do_convert_x(call: &NativeCall<'_>) -> R<Sexp> {
    convert(call, false)
}

unsafe fn do_convert_y(call: &NativeCall<'_>) -> R<Sexp> {
    convert(call, true)
}

/// The regions a coordinate passes through on its way from user coordinates to the device,
/// each `[low, high]` in the enclosing region's fractions, for one axis.
struct AxisFrames {
    inner: [f64; 2],
    figure: [f64; 2],
    plot: [f64; 2],
    window: [f64; 2],
    usr: [f64; 2],
    log: bool,
    device: [f64; 2],
    size: f64,
    figure_inches: f64,
    line_inches: f64,
    char_inches: f64,
}

fn axis_frames(device: &Device, vertical: bool) -> AxisFrames {
    let axis = usize::from(vertical);
    let pick = |region: [f64; 4]| [region[2 * axis], region[2 * axis + 1]];
    let extent = device.device_extent();
    AxisFrames {
        inner: pick(device.inner_region()),
        figure: pick(device.figure_region()),
        plot: pick(device.plot_region()),
        window: pick(device.pars.window),
        usr: pick(device.pars.usr),
        log: if vertical {
            device.pars.ylog
        } else {
            device.pars.xlog
        },
        device: pick(extent),
        size: device.size()[axis],
        figure_inches: device.figure_size()[axis],
        line_inches: device.pars.mex * device.line_inches(),
        char_inches: device.char_inches()[1] * device.pars.cex,
    }
}

fn lerp(range: [f64; 2], fraction: f64) -> f64 {
    range[0] + fraction * (range[1] - range[0])
}

fn unlerp(range: [f64; 2], value: f64) -> f64 {
    (value - range[0]) / (range[1] - range[0])
}

/// A coordinate in unit `unit` as a fraction of the device.
fn to_ndc(device: &Device, value: f64, unit: i32, vertical: bool) -> f64 {
    let frames = axis_frames(device, vertical);
    let figure_to_ndc = |fraction: f64| lerp(frames.inner, lerp(frames.figure, fraction));
    match unit {
        1 => unlerp(frames.device, value),
        2 => value,
        7 => lerp(frames.inner, value),
        8 => figure_to_ndc(value),
        13 => {
            let value = if frames.log { value.log10() } else { value };
            figure_to_ndc(lerp(frames.window, unlerp(frames.usr, value)))
        }
        14 => value / frames.size,
        15 => figure_to_ndc(value * frames.line_inches / frames.figure_inches),
        16 => figure_to_ndc(value * frames.char_inches / frames.figure_inches),
        _ => figure_to_ndc(lerp(frames.plot, value)),
    }
}

fn from_ndc(device: &Device, ndc: f64, unit: i32, vertical: bool) -> f64 {
    let frames = axis_frames(device, vertical);
    let ndc_to_figure = |ndc: f64| unlerp(frames.figure, unlerp(frames.inner, ndc));
    match unit {
        1 => lerp(frames.device, ndc),
        2 => ndc,
        7 => unlerp(frames.inner, ndc),
        8 => ndc_to_figure(ndc),
        13 => {
            let value = lerp(frames.usr, unlerp(frames.window, ndc_to_figure(ndc)));
            if frames.log { 10f64.powf(value) } else { value }
        }
        14 => ndc * frames.size,
        15 => ndc_to_figure(ndc) * frames.figure_inches / frames.line_inches,
        16 => ndc_to_figure(ndc) * frames.figure_inches / frames.char_inches,
        _ => unlerp(frames.plot, ndc_to_figure(ndc)),
    }
}

// graphics: perspective plots and dendrograms.

type Matrix4 = [[f64; 4]; 4];

fn multiply(left: &Matrix4, right: &Matrix4) -> Matrix4 {
    let mut product = [[0.0; 4]; 4];
    for (row, product_row) in product.iter_mut().enumerate() {
        for (column, cell) in product_row.iter_mut().enumerate() {
            *cell = (0..4)
                .map(|inner| left[row][inner] * right[inner][column])
                .sum();
        }
    }
    product
}

fn identity() -> Matrix4 {
    let mut matrix = [[0.0; 4]; 4];
    for (index, row) in matrix.iter_mut().enumerate() {
        row[index] = 1.0;
    }
    matrix
}

fn translation(offset: [f64; 3]) -> Matrix4 {
    let mut matrix = identity();
    matrix[3][..3].copy_from_slice(&offset);
    matrix
}

fn scaling(factors: [f64; 3]) -> Matrix4 {
    let mut matrix = identity();
    for (index, factor) in factors.iter().enumerate() {
        matrix[index][index] = *factor;
    }
    matrix
}

/// A rotation of row vectors by `degrees` about the x axis, or about the y axis.
fn rotation(degrees: f64, about_y: bool) -> Matrix4 {
    let (sine, cosine) = degrees.to_radians().sin_cos();
    let mut matrix = identity();
    if about_y {
        matrix[0][0] = cosine;
        matrix[0][2] = -sine;
        matrix[2][0] = sine;
        matrix[2][2] = cosine;
    } else {
        matrix[1][1] = cosine;
        matrix[1][2] = sine;
        matrix[2][1] = -sine;
        matrix[2][2] = cosine;
    }
    matrix
}

/// `C_persp(x, y, z, xlim, ylim, zlim, theta, phi, r, d, scale, expand, col, border, ltheta,
/// lphi, shade, box, axes, nticks, ticktype, xlab, ylab, zlab, ...)`: draws the surface `z`
/// over the grid `x` by `y` as GNU R does. The limits' box, scaled to a cube about the origin,
/// goes through the rotations and the perspective projection; the plot window fits the
/// projected box at aspect ratio 1. The facets are drawn back to front, so nearer ones cover
/// farther ones, between the box's hidden edges and its visible ones. Returns the viewing
/// transformation.
unsafe fn do_persp(call: &NativeCall<'_>) -> R<Sexp> {
    let reals = |index: usize| -> R<Vec<f64>> {
        Ok(values::reals(coerce_vector(call.arg(index), SexpType::Real)?).to_vec())
    };
    let x = reals(0)?;
    if x.len() < 2 {
        return Err(error("invalid 'x' argument"));
    }
    let y = reals(1)?;
    if y.len() < 2 {
        return Err(error("invalid 'y' argument"));
    }
    let z = reals(2)?;
    if values::dims(call.arg(2)).as_deref() != Some(&[x.len(), y.len()][..]) {
        return Err(error("invalid 'z' argument"));
    }
    let mut boxes = [[0.0; 2]; 3];
    for (axis, name) in ["x", "y", "z"].into_iter().enumerate() {
        let limits = reals(3 + axis)?;
        let [low, high] = limits[..] else {
            return Err(error(format!("invalid '{name}lim' argument")));
        };
        boxes[axis] = [low, high];
    }
    let mut centre = [0.0; 3];
    let mut half = [0.0; 3];
    for (axis, name) in ["x", "y", "z"].into_iter().enumerate() {
        let [low, high] = boxes[axis];
        if !low.is_finite() || !high.is_finite() || low >= high {
            return Err(error(format!("invalid '{name}' limits")));
        }
        centre[axis] = (low + high) / 2.0;
        half[axis] = (high - low) / 2.0;
    }
    let scalar = |index: usize| values::as_real_scalar(call.arg(index));
    let (theta, phi, distance, viewing) = (scalar(6), scalar(7), scalar(8), scalar(9));
    let scale = values::as_logical_scalar(call.arg(10));
    let expand = scalar(11);
    let (col, border) = (call.arg(12), call.arg(13));
    let (light_theta, light_phi) = (scalar(14), scalar(15));
    let mut shade = scalar(16);
    let draw_box = values::as_logical_scalar(call.arg(17)) == 1;
    let draw_axes = values::as_logical_scalar(call.arg(18)) == 1;
    let ticks = values::as_integer_scalar(call.arg(19));
    let tick_type = values::as_integer_scalar(call.arg(20));
    let mut labels = Vec::with_capacity(3);
    for (index, name) in ["xlab", "ylab", "zlab"].into_iter().enumerate() {
        let label = call.arg(21 + index);
        if label.kind() != SexpType::String || length(label) < 1 {
            return Err(error(format!(
                "'{name}' must be a character vector of length 1"
            )));
        }
        labels
            .push(values::string_at(label, 0).map_or_else(String::new, |label| label.into_owned()));
    }
    if shade.is_finite() && shade <= 0.0 {
        shade = 1.0;
    }
    let mut lighting = light_theta.is_finite() && light_phi.is_finite() && shade.is_finite();
    // GNU R equalizes the axes only for `scale = FALSE`; NA keeps them scaled.
    if scale == 0 {
        let largest = half.iter().copied().fold(f64::MIN, f64::max);
        half = [largest; 3];
    }
    if !theta.is_finite()
        || !phi.is_finite()
        || !distance.is_finite()
        || !viewing.is_finite()
        || viewing < 0.0
        || distance < 0.0
    {
        return Err(error("invalid viewing parameters"));
    }
    if !expand.is_finite() || expand < 0.0 {
        return Err(error("invalid 'expand' value"));
    }
    if ticks == i32::MIN || ticks < 0 {
        return Err(error("invalid 'nticks' value"));
    }
    if tick_type == i32::MIN || !(1..=2).contains(&tick_type) {
        return Err(error("invalid 'ticktype' value"));
    }
    let light = if lighting {
        let steps = [rotation(-light_phi, false), z_rotation(light_theta)];
        let transform = steps
            .iter()
            .fold(identity(), |product, step| multiply(&product, step));
        transform_point([0.0, -1.0, 0.0, 1.0], &transform)
    } else {
        [0.0; 4]
    };
    let mut perspective = identity();
    perspective[2][3] = -1.0 / viewing;
    let steps = [
        translation(centre.map(|centre| -centre)),
        scaling([1.0 / half[0], 1.0 / half[1], expand / half[2]]),
        rotation(-90.0, false),
        rotation(-theta, true),
        rotation(phi, false),
        translation([0.0, 0.0, -distance - viewing]),
        perspective,
    ];
    let transform = steps
        .iter()
        .fold(identity(), |product, step| multiply(&product, step));
    let project = |point: [f64; 3]| {
        let image = transform_point([point[0], point[1], point[2], 1.0], &transform);
        [image[0] / image[3], image[1] / image[3]]
    };
    let mut warnings = Vec::new();
    let window = with_inline_pars(call, 24, |device| {
        let background = device.pars.bg;
        let colours = if length(col) == 0 {
            vec![background]
        } else {
            (0..length(col))
                .map(|index| colour_at(col, index, background, background))
                .collect::<R<Vec<Colour>>>()?
        };
        if colours[0] >> 24 != 0xFF {
            lighting = false;
        }
        let edge = colour_at(border, 0, device.pars.fg, background)?;
        if length(border) > 1 {
            device.pars.fg = edge;
        }
        device.pars.xlog = false;
        device.pars.ylog = false;
        // The window is symmetric about the projected origin and holds every corner of the box.
        let mut extent = [[0.0f64; 2]; 2];
        for corner in 0..8 {
            let point = project([
                boxes[0][corner >> 2 & 1],
                boxes[1][corner >> 1 & 1],
                boxes[2][corner & 1],
            ]);
            for axis in 0..2 {
                extent[axis] = [
                    extent[axis][0].min(point[axis]),
                    extent[axis][1].max(point[axis]),
                ];
            }
        }
        let pin = device.plot_size();
        let delta = extent.map(|range| (range[1] - range[0]).abs());
        let fit = (pin[0] / delta[0]).min(pin[1] / delta[1]);
        let plot_region = device.plot_region();
        let pars = &mut device.pars;
        let pad = [0, 1].map(|axis| 0.5 * (pin[axis] / fit - delta[axis]));
        let (x_window, xaxp) = scale_axis(
            [extent[0][0] - pad[0], extent[0][1] + pad[0]],
            pars.xaxs,
            false,
            pars.lab[0],
            1,
            &mut warnings,
        )?;
        let (y_window, yaxp) = scale_axis(
            [extent[1][0] - pad[1], extent[1][1] + pad[1]],
            pars.yaxs,
            false,
            pars.lab[1],
            2,
            &mut warnings,
        )?;
        pars.usr = [x_window[0], x_window[1], y_window[0], y_window[1]];
        pars.window = plot_region;
        pars.xaxp = xaxp;
        pars.yaxp = yaxp;
        let window = (pars.usr, pars.window, xaxp, yaxp);
        let pars = device.pars.clone();
        let [x_axis, y_axis] = user_axes(device);
        let inches = |point: [f64; 2]| [x_axis.inches(point[0]), y_axis.inches(point[1])];
        let clip = clip_rect(device);
        let mut edges_done = [false; 12];
        if draw_box {
            persp_box(device, clip, &boxes, &project, false, &mut edges_done)?;
            if draw_axes {
                let figure = region_rect(device, 8);
                let axes = PerspAxes {
                    boxes: &boxes,
                    project: &project,
                    ticks,
                    detailed: tick_type == 2,
                    clip: figure,
                };
                draw_persp_axes(device, &axes, &labels)?;
            }
        }
        let rows = x.len();
        let columns = y.len();
        let mut order: Vec<(f64, usize)> = Vec::with_capacity((rows - 1) * (columns - 1));
        for j in 0..columns - 1 {
            for i in 0..rows - 1 {
                // The depth ignores z, which would make facets of steep surfaces flicker
                // in front of their neighbours.
                let mut farthest = f64::MIN;
                for (di, dj) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                    let point = [x[i + di], y[j + dj], 0.0, 1.0];
                    if point[0].is_finite() && point[1].is_finite() {
                        farthest = farthest.max(transform_point(point, &transform)[3]);
                    }
                }
                order.push((-farthest, i + j * (rows - 1)));
            }
        }
        rsort_with_index(&mut order);
        let stroke = par_stroke(&pars, edge);
        let scales = [1.0 / half[0], 1.0 / half[1], expand / half[2]];
        for (_, facet) in order {
            let i = facet % (rows - 1);
            let j = facet / (rows - 1);
            let at = |di: usize, dj: usize| z[i + di + (j + dj) * rows];
            let mut fill = colours[facet % colours.len()];
            if lighting {
                let u = [
                    scales[0] * (x[i + 1] - x[i]),
                    scales[1] * (y[j] - y[j + 1]),
                    scales[2] * (at(1, 0) - at(0, 1)),
                ];
                let v = [
                    scales[0] * (x[i + 1] - x[i]),
                    scales[1] * (y[j + 1] - y[j]),
                    scales[2] * (at(1, 1) - at(0, 0)),
                ];
                let factor = facet_shade(u, v, light, shade);
                if !factor.is_finite() {
                    continue;
                }
                let channel =
                    |shift: u32| ((factor * f64::from(fill >> shift & 0xFF)) as u32) & 0xFF;
                fill = channel(0) | channel(8) << 8 | channel(16) << 16 | 0xFF00_0000;
            }
            let corners: Vec<[f64; 2]> = [(0, 0), (1, 0), (1, 1), (0, 1)]
                .into_iter()
                .map(|(di, dj)| [x[i + di], y[j + dj], at(di, dj)])
                .filter(|point| point.iter().all(|value| value.is_finite()))
                .map(|point| inches(project(point)))
                .collect();
            if corners.len() > 2 {
                push_shape(
                    device,
                    clip,
                    Shape::Path {
                        points: corners,
                        closed: true,
                        fill,
                        stroke: Some(stroke),
                    },
                )?;
            }
        }
        if draw_box {
            persp_box(device, clip, &boxes, &project, true, &mut edges_done)?;
        }
        Ok(window)
    })?;
    for warning in warnings {
        call.warning(warning)?;
    }
    with_device(|device| {
        let pars = &mut device.pars;
        (pars.usr, pars.window, pars.xaxp, pars.yaxp) = window;
        pars.xlog = false;
        pars.ylog = false;
        Ok(())
    })?;
    let result = alloc(SexpType::Real, 16)?;
    let cells = values::reals_mut(result);
    for column in 0..4 {
        for row in 0..4 {
            cells[column * 4 + row] = transform[row][column];
        }
    }
    let dim = values::integer_vector(&[4, 4])?;
    values::set_attr(result, symbols().dim, dim)?;
    Ok(result)
}

/// A row vector times a transformation.
fn transform_point(point: [f64; 4], transform: &Matrix4) -> [f64; 4] {
    let mut image = [0.0; 4];
    for (column, cell) in image.iter_mut().enumerate() {
        *cell = (0..4).map(|row| point[row] * transform[row][column]).sum();
    }
    image
}

/// A rotation of row vectors by `degrees` about the z axis.
fn z_rotation(degrees: f64) -> Matrix4 {
    let (sine, cosine) = degrees.to_radians().sin_cos();
    let mut matrix = identity();
    matrix[0][0] = cosine;
    matrix[1][0] = -sine;
    matrix[1][1] = cosine;
    matrix[0][1] = sine;
    matrix
}

/// How brightly the facet spanned by the diagonals `u` and `v` reflects the light from
/// direction `light`, between 0 and 1, sharpened by the power `shade`.
fn facet_shade(u: [f64; 3], v: [f64; 3], light: [f64; 4], shade: f64) -> f64 {
    let mut normal = [
        u[1] * v[2] - u[2] * v[1],
        u[2] * v[0] - u[0] * v[2],
        u[0] * v[1] - u[1] * v[0],
    ];
    let mut size = normal.iter().map(|value| value * value).sum::<f64>().sqrt();
    if size == 0.0 {
        size = 1.0;
    }
    for value in &mut normal {
        *value /= size;
    }
    let lit = 0.5 * (normal[0] * light[0] + normal[1] * light[1] + normal[2] * light[2] + 1.0);
    lit.powf(shade)
}

/// The corners of the box, as which end of the x, y and z limits each takes.
const BOX_VERTICES: [[usize; 3]; 8] = [
    [0, 0, 0],
    [0, 0, 1],
    [0, 1, 0],
    [0, 1, 1],
    [1, 0, 0],
    [1, 0, 1],
    [1, 1, 0],
    [1, 1, 1],
];

/// The box's faces, as the corners met tracing each one.
const BOX_FACES: [[usize; 4]; 6] = [
    [0, 1, 5, 4],
    [2, 6, 7, 3],
    [0, 2, 3, 1],
    [4, 5, 7, 6],
    [0, 4, 6, 2],
    [1, 3, 7, 5],
];

/// The box's edges, numbered so that an edge two faces share is drawn only once, in the order
/// tracing each face meets them.
const BOX_EDGES: [[usize; 4]; 6] = [
    [0, 1, 2, 3],
    [4, 5, 6, 7],
    [8, 7, 9, 0],
    [2, 10, 5, 11],
    [3, 11, 4, 8],
    [9, 6, 10, 1],
];

/// Draws the edges of the box's faces that face away from the eye, solid, or with `front`
/// the remaining edges of the faces toward it, dotted. Drawing the far ones before the
/// surface and the near ones after hides the edges behind it.
fn persp_box(
    device: &mut Device,
    clip: Rect,
    boxes: &[[f64; 2]; 3],
    project: &dyn Fn([f64; 3]) -> [f64; 2],
    front: bool,
    edges_done: &mut [bool; 12],
) -> R<()> {
    let pars = device.pars.clone();
    let stroke = stroke_with(
        &pars,
        pars.col,
        if front { LTY_DOTTED } else { LTY_SOLID },
        pars.lwd,
    );
    let [x_axis, y_axis] = user_axes(device);
    for (face, edges) in BOX_FACES.iter().zip(BOX_EDGES) {
        let corners = face.map(|vertex| {
            let [i, j, k] = BOX_VERTICES[vertex];
            project([boxes[0][i], boxes[1][j], boxes[2][k]])
        });
        let d = [corners[1][0] - corners[0][0], corners[1][1] - corners[0][1]];
        let e = [corners[2][0] - corners[1][0], corners[2][1] - corners[1][1]];
        let nearby = d[0] * e[1] - d[1] * e[0] < 0.0;
        if nearby != front {
            continue;
        }
        for (side, edge) in edges.into_iter().enumerate() {
            if std::mem::replace(&mut edges_done[edge], true) {
                continue;
            }
            let ends = [corners[side], corners[(side + 1) % 4]]
                .map(|point| [x_axis.inches(point[0]), y_axis.inches(point[1])]);
            push_line(device, clip, ends.to_vec(), stroke)?;
        }
    }
    Ok(())
}

/// What the axes of a perspective plot are drawn from.
struct PerspAxes<'a> {
    boxes: &'a [[f64; 2]; 3],
    project: &'a dyn Fn([f64; 3]) -> [f64; 2],
    ticks: i32,
    detailed: bool,
    clip: Rect,
}

/// The corner each candidate axis starts from: axes 0 to 3 run along the bottom of the box,
/// 4 to 7 up its vertical edges.
const AXIS_STARTS: [usize; 8] = [0, 0, 2, 4, 0, 4, 2, 6];

/// The direction each candidate axis's ticks point, away from the box.
const AXIS_TICKS: [[f64; 3]; 8] = [
    [0.0, -1.0, -1.0],
    [-1.0, 0.0, -1.0],
    [0.0, 1.0, -1.0],
    [1.0, 0.0, -1.0],
    [-1.0, -1.0, 0.0],
    [1.0, -1.0, 0.0],
    [-1.0, 1.0, 0.0],
    [1.0, 1.0, 0.0],
];

/// Labels the x and y axes along the bottom edges that meet at the lowest projected corner
/// of the box's floor, and the z axis up the edge at its leftmost corner.
unsafe fn draw_persp_axes(device: &mut Device, axes: &PerspAxes<'_>, labels: &[String]) -> R<()> {
    let boxes = axes.boxes;
    let floor = [
        (axes.project)([boxes[0][0], boxes[1][0], boxes[2][0]]),
        (axes.project)([boxes[0][1], boxes[1][0], boxes[2][0]]),
        (axes.project)([boxes[0][0], boxes[1][1], boxes[2][0]]),
        (axes.project)([boxes[0][1], boxes[1][1], boxes[2][0]]),
    ];
    let lowest = |coordinate: usize| {
        (0..4).find(|&corner| {
            (0..4).all(|other| floor[corner][coordinate] <= floor[other][coordinate])
        })
    };
    let (x_axis, y_axis) = match lowest(1) {
        Some(0) => (0, 1),
        Some(1) => (0, 3),
        Some(2) => (2, 1),
        Some(3) => (2, 3),
        _ => {
            interp::conditions::warning("Axis orientation not calculated".to_owned())?;
            (0, 0)
        }
    };
    draw_persp_axis(device, axes, x_axis, 0, &labels[0])?;
    draw_persp_axis(device, axes, y_axis, 1, &labels[1])?;
    let z_axis = match lowest(0) {
        Some(corner) => corner + 4,
        None => {
            interp::conditions::warning("Axis orientation not calculated".to_owned())?;
            0
        }
    };
    draw_persp_axis(device, axes, z_axis, 2, &labels[2])
}

/// Draws one axis of a perspective plot: candidate `axis` along dimension `dimension`, its
/// label beside its middle, and either an arrow showing which way values grow or ticks with
/// labels at pretty values.
unsafe fn draw_persp_axis(
    device: &mut Device,
    axes: &PerspAxes<'_>,
    axis: usize,
    dimension: usize,
    label: &str,
) -> R<()> {
    const TICK_LENGTH: f64 = 0.03;
    let boxes = axes.boxes;
    let range = boxes[dimension];
    let (mut low, mut high) = (range[0], range[1]);
    let slack = 0.1 * (high - low);
    let mut intervals = (axes.ticks - 1).max(1);
    let mut tries = intervals;
    let mut warnings = Vec::new();
    engine::pretty_axis(&mut low, &mut high, &mut intervals, &mut warnings)?;
    // A pretty range rarely reaches far past the limits; when it does, ask for more steps.
    while (low < range[0] - slack || range[1] + slack < high) && tries < 20 {
        tries += 1;
        intervals = tries;
        low = range[0];
        high = range[1];
        engine::pretty_axis(&mut low, &mut high, &mut intervals, &mut warnings)?;
    }
    for warning in warnings {
        interp::conditions::warning(warning)?;
    }
    let start = BOX_VERTICES[AXIS_STARTS[axis]];
    let along = |value: f64| {
        let mut point = [0, 1, 2].map(|dimension| boxes[dimension][start[dimension]]);
        point[dimension] = value;
        point
    };
    let outward = |point: [f64; 3], steps: f64| {
        [0, 1, 2].map(|dimension| {
            point[dimension]
                + steps
                    * TICK_LENGTH
                    * (boxes[dimension][1] - boxes[dimension][0])
                    * AXIS_TICKS[axis][dimension]
        })
    };
    let first = outward(along(low), 1.0);
    let mut last = first;
    last[dimension] = high;
    let mut middle = outward(first, if axes.detailed { 2.5 } else { 1.0 });
    middle[dimension] = (low + high) / 2.0;
    let pars = device.pars.clone();
    let [x_axis, y_axis] = user_axes(device);
    let inches = |point: [f64; 3]| {
        let projected = (axes.project)(point);
        [x_axis.inches(projected[0]), y_axis.inches(projected[1])]
    };
    let (from, to) = ((axes.project)(first), (axes.project)(last));
    let across = (to[0] - from[0]).abs();
    let rise = if to[0] > from[0] {
        to[1] - from[1]
    } else {
        from[1] - to[1]
    };
    let angle = if across == 0.0 {
        if rise > 0.0 { 90.0 } else { 270.0 }
    } else {
        rise.atan2(across).to_degrees()
    };
    push_text(
        device,
        axes.clip,
        inches(middle),
        &[label.to_owned()],
        angle,
        0.5,
        0.5,
        pars.cex * pars.cex_lab,
        pars.font_lab,
        pars.col,
    )?;
    let stroke = par_stroke(&pars, pars.col);
    let cex = pars.cex * pars.cex_axis;
    if !axes.detailed {
        let (tail, tip) = (inches(first), inches(last));
        push_line(device, axes.clip, vec![tail, tip], stroke)?;
        let direction = (tip[1] - tail[1]).atan2(tip[0] - tail[0]);
        let back = direction + std::f64::consts::PI;
        let spread = 10f64.to_radians();
        let barb = |turn: f64| {
            [
                tip[0] + 0.1 * (back + turn).cos(),
                tip[1] + 0.1 * (back + turn).sin(),
            ]
        };
        if (tip[0] - tail[0]).hypot(tip[1] - tail[1]) >= 1e-3 {
            push_line(
                device,
                axes.clip,
                vec![barb(spread), tip, barb(-spread)],
                stroke,
            )?;
        }
        return Ok(());
    }
    let at = at_vector([low, high, f64::from(intervals)], range, 7, false);
    let tick_labels = axis_labels(nil(), &at)?.unwrap_or_default();
    for (value, text) in at.iter().zip(tick_labels) {
        let base = along(*value);
        let tick = outward(base, 1.0);
        push_line(device, axes.clip, vec![inches(base), inches(tick)], stroke)?;
        push_label(
            device,
            axes.clip,
            inches(outward(base, 2.0)),
            &text,
            0.0,
            0.5,
            0.5,
            cex,
            pars.font_axis,
            pars.col,
        )?;
    }
    Ok(())
}

/// `C_dendwindow(n, merge, height, hang, labels, ...)`: the plot window of a dendrogram of
/// `n` merges, its leaves at 1 to `n + 1` and its heights from the lowest hanging leaf to the
/// root, with room below for the longest leaf label, measured as GNU R measures it.
unsafe fn do_dend_window(call: &NativeCall<'_>) -> R<Sexp> {
    let tree = dendrogram_arguments(call, false)?;
    let merges = tree.heights.len();
    let ymin = with_inline_pars(call, 5, |device| {
        let cex = device.pars.cex * device.pars.inline_cex;
        let font = device.pars.font;
        let offset = text_inches(device, "m", cex, font)?;
        let label_inches = (0..=merges)
            .map(|leaf| match values::string_at(tree.labels, leaf) {
                Some(label) => Ok(text_inches(device, &label, cex, font)? + offset),
                None => Ok(0.0),
            })
            .collect::<R<Vec<f64>>>()?;
        let plot = region_rect(device, 17);
        let pin = plot.y1 - plot.y0;
        let ymax = tree.heights.iter().copied().fold(tree.heights[0], f64::max);
        let mut ymin = tree.heights.iter().copied().fold(tree.heights[0], f64::min);
        // The scale leaves room below the tree for the label that reaches lowest, assuming
        // the tree itself fills the plot region.
        let yrange;
        let mut deepest = 0usize;
        let mut depth = f64::MIN;
        if tree.hang >= 0.0 {
            ymin = ymax - (1.0 + tree.hang) * (ymax - ymin);
            yrange = ymax - ymin;
            let mut leaf_heights = vec![0.0; merges + 1];
            for (merge, height) in tree.heights.iter().enumerate() {
                for child in [tree.left[merge], tree.right[merge]] {
                    if child < 0
                        && let Some(slot) = leaf_heights.get_mut((-child - 1) as usize)
                    {
                        *slot = *height;
                    }
                }
            }
            for (leaf, height) in leaf_heights.iter().enumerate() {
                let reach = (ymax - height) / yrange * pin + label_inches[leaf];
                if reach > depth {
                    depth = reach;
                    deepest = leaf;
                }
            }
        } else {
            yrange = ymax;
            for (leaf, inches) in label_inches.iter().enumerate() {
                if pin + inches > depth {
                    depth = pin + inches;
                    deepest = leaf;
                }
            }
        }
        Ok(ymax - pin / (pin - label_inches[deepest]) * yrange)
    })?;
    let ymax = tree.heights.iter().copied().fold(tree.heights[0], f64::max);
    let mut warnings = Vec::new();
    with_started_plot(|device| {
        let window = device.plot_region();
        let pars = &mut device.pars;
        let x_limits = [1.0, (merges + 1) as f64];
        let (x, xaxp) = scale_axis(x_limits, pars.xaxs, false, pars.lab[0], 1, &mut warnings)?;
        let (y, yaxp) = scale_axis(
            [ymin, ymax],
            pars.yaxs,
            false,
            pars.lab[1],
            2,
            &mut warnings,
        )?;
        pars.xlog = false;
        pars.ylog = false;
        pars.usr = [x[0], x[1], y[0], y[1]];
        pars.window = window;
        pars.xaxp = xaxp;
        pars.yaxp = yaxp;
        Ok(())
    })?;
    for warning in warnings {
        call.warning(warning)?;
    }
    Ok(nil())
}

/// The tree `plot.hclust` hands `C_dend` and `C_dendwindow`: for each merge its two children
/// (a leaf as minus its number, a cluster as its merge's number) and height, the leaves'
/// labels, and `hang`. `C_dend` also takes the leaves' positions along the axis.
struct DendrogramTree {
    left: Vec<i32>,
    right: Vec<i32>,
    heights: Vec<f64>,
    positions: Vec<f64>,
    hang: f64,
    labels: Sexp,
}

unsafe fn dendrogram_arguments(call: &NativeCall<'_>, positioned: bool) -> R<DendrogramTree> {
    let invalid = || error("invalid dendrogram input");
    let merges = values::as_integer_scalar(call.arg(0));
    if merges == NA_INTEGER || merges < 2 {
        return Err(invalid());
    }
    let merges = merges as usize;
    let merge = call.arg(1);
    let heights = call.arg(2);
    if merge.kind() != SexpType::Integer || length(merge) != 2 * merges {
        return Err(invalid());
    }
    if heights.kind() != SexpType::Real || length(heights) != merges {
        return Err(invalid());
    }
    let merge = values::ints(merge);
    let mut next = 3;
    let positions = if positioned {
        let order = call.arg(next);
        next += 1;
        if length(order) != merges + 1 {
            return Err(invalid());
        }
        reals_of(order)?
    } else {
        Vec::new()
    };
    let hang = values::as_real_scalar(call.arg(next));
    let labels = call.arg(next + 1);
    if !hang.is_finite() || labels.kind() != SexpType::String || length(labels) != merges + 1 {
        return Err(invalid());
    }
    Ok(DendrogramTree {
        left: merge[..merges].to_vec(),
        right: merge[merges..].to_vec(),
        heights: values::reals(heights).to_vec(),
        positions,
        hang,
        labels,
    })
}

/// `C_dend(n, merge, height, order, hang, labels, ...)`: draws a vertical dendrogram, each
/// leaf's label hanging below it, as `plot.hclust` asks.
unsafe fn do_dend(call: &NativeCall<'_>) -> R<Sexp> {
    let mut tree = dendrogram_arguments(call, true)?;
    let merges = tree.heights.len();
    tree.hang *= tree.heights[merges - 1] - tree.heights[0];
    with_inline_pars(call, 6, |device| {
        let pars = device.pars.clone();
        let cex = pars.cex * pars.inline_cex;
        let [x_axis, y_axis] = user_axes(device);
        let offset = text_inches(device, "m", cex, pars.font)? / y_axis.scale;
        // Like titles, the tree may draw into the figure region but not beyond it.
        let clip = if pars.xpd == 2 {
            device_rect(device)
        } else {
            region_rect(device, 8)
        };
        let style = DendrogramStyle {
            x_axis,
            y_axis,
            offset,
            clip,
            cex,
            stroke: par_stroke(&pars, pars.col),
        };
        draw_dendrogram(device, &tree, &style, merges)?;
        Ok(())
    })?;
    Ok(nil())
}

struct DendrogramStyle {
    x_axis: UserAxis,
    y_axis: UserAxis,
    offset: f64,
    clip: Rect,
    cex: f64,
    stroke: Stroke,
}

/// Draws the subtree under merge `node` (numbered from 1) and returns where its stem meets
/// the merge above, in user coordinates.
unsafe fn draw_dendrogram(
    device: &mut Device,
    tree: &DendrogramTree,
    style: &DendrogramStyle,
    node: usize,
) -> R<[f64; 2]> {
    let invalid = || error("invalid dendrogram input");
    let height = *tree.heights.get(node - 1).ok_or_else(invalid)?;
    let mut ends = [[0.0; 2]; 2];
    for (end, child) in ends
        .iter_mut()
        .zip([tree.left[node - 1], tree.right[node - 1]])
    {
        *end = if child > 0 {
            draw_dendrogram(device, tree, style, child as usize)?
        } else {
            let leaf = (-child - 1) as usize;
            let x = *tree.positions.get(leaf).ok_or_else(invalid)?;
            let y = if tree.hang >= 0.0 {
                height - tree.hang
            } else {
                0.0
            };
            if let Some(label) = values::string_at(tree.labels, leaf) {
                let anchor = [
                    style.x_axis.inches(x),
                    style.y_axis.inches(y - style.offset),
                ];
                let (font, colour) = (device.pars.font, device.pars.col);
                push_text(
                    device,
                    style.clip,
                    anchor,
                    &[label.into_owned()],
                    90.0,
                    1.0,
                    0.3,
                    style.cex,
                    font,
                    colour,
                )?;
            }
            [x, y]
        };
    }
    let [[xl, yl], [xr, yr]] = ends;
    let points = [[xl, yl], [xl, height], [xr, height], [xr, yr]]
        .map(|[x, y]| [style.x_axis.inches(x), style.y_axis.inches(y)]);
    push_line(device, style.clip, points.to_vec(), style.stroke)?;
    Ok([0.5 * (xl + xr), height])
}

/// `xspline(x, y, shape, open, repEnds, draw, col, border, ...)`: draws the X-spline, or
/// without drawing returns its points in user coordinates.
unsafe fn do_xspline(call: &NativeCall<'_>) -> R<Sexp> {
    let x = reals_of(call.arg(0))?;
    let y = reals_of(call.arg(1))?;
    let shapes = reals_of(call.arg(2))?;
    let open = values::as_logical_scalar(call.arg(3)) != 0;
    let repeat_ends = values::as_logical_scalar(call.arg(4)) != 0;
    let draw = values::as_logical_scalar(call.arg(5)) == 1;
    let (col, border) = (call.arg(6), call.arg(7));
    let points = with_inline_pars(call, 8, |device| {
        let pars = device.pars.clone();
        let [x_axis, y_axis] = user_axes(device);
        let control_x: Vec<f64> = x
            .iter()
            .map(|value| x_axis.inches(*value) * 1200.0)
            .collect();
        let control_y: Vec<f64> = y
            .iter()
            .map(|value| y_axis.inches(*value) * 1200.0)
            .collect();
        let [width, height] = device.size().map(|inches| inches * 1200.0);
        let (xs, ys) = engine::xspline_points(
            &control_x,
            &control_y,
            &shapes,
            open,
            repeat_ends,
            (width * width + height * height).sqrt(),
            |[x, y]| [x / 1200.0, y / 1200.0],
        )?;
        if !draw {
            return Ok(Some((
                xs.iter()
                    .map(|value| x_axis.user(*value))
                    .collect::<Vec<f64>>(),
                ys.iter()
                    .map(|value| y_axis.user(*value))
                    .collect::<Vec<f64>>(),
            )));
        }
        let clip = clip_rect(device);
        let fill = if open {
            TRANSPARENT_WHITE
        } else {
            colour_at(col, 0, TRANSPARENT_WHITE, pars.bg)?
        };
        let outline = colour_at(border, 0, pars.fg, pars.bg)?;
        let stroke = stroke_with(&pars, outline, pars.lty, pars.lwd);
        push_shape(
            device,
            clip,
            Shape::Path {
                points: xs.iter().zip(&ys).map(|(x, y)| [*x, *y]).collect(),
                closed: !open,
                fill,
                stroke: Some(stroke),
            },
        )?;
        Ok(None)
    })?;
    match points {
        Some((xs, ys)) => {
            let x = values::real_vector(&xs)?;
            interp::heap().root(x);
            let y = values::real_vector(&ys)?;
            interp::heap().root(y);
            values::named_list(&[("x", x), ("y", y)])
        }
        None => Ok(nil()),
    }
}

/// `locator` and `identify` on a device without a pointer: nothing is located.
unsafe fn do_locator(_: &NativeCall<'_>) -> R<Sexp> {
    with_device(|_| Ok(()))?;
    Ok(nil())
}

unsafe fn do_identify(_: &NativeCall<'_>) -> R<Sexp> {
    with_device(|_| Ok(()))?;
    values::logical_vector(&[])
}

// graphics: drawing.
//
// Drawing routines record shapes on the device's current page in inches from its
// bottom-left corner. Positions follow GNU R's base graphics: a margin line is
// `mex * csi` inches, text sits on a margin line by its baseline, offset by `ylbias`, and
// symbols are sized from half the character height.

/// Runs a drawing routine with the inline graphical parameters among a call's arguments after
/// its first `fixed` ones in force, as GNU R's high-level and low-level plotting functions do,
/// and restores the device's parameters afterwards.
unsafe fn with_inline_pars<T>(
    call: &NativeCall<'_>,
    fixed: usize,
    action: impl FnOnce(&mut Device) -> R<T>,
) -> R<T> {
    let mut warnings = Vec::new();
    let result = with_plot(|device| {
        let saved = device.pars.clone();
        let mut outcome = Ok(());
        for arg in call.args.iter().skip(fixed) {
            if arg.tag.kind() != SexpType::Symbol || arg.value == nil() {
                continue;
            }
            let name = values::symbol_name(arg.tag);
            // High-level plotting functions pass their own arguments on through `...`, so
            // GNU R lets these names by without a warning.
            let plot_argument = matches!(
                name.as_ref(),
                "xlim" | "ylim" | "asp" | "main" | "sub" | "xlab" | "ylab"
            );
            if plot_argument
                || REGION_PARS.contains(&name.as_ref())
                || matches!(name.as_ref(), "new" | "usr" | "xlog" | "ylog" | "ask")
            {
                continue;
            }
            if get_par(device, &name).is_none() {
                warnings.push(format!("\"{name}\" is not a graphical parameter"));
                continue;
            }
            if READ_ONLY_PARS.contains(&name.as_ref()) {
                continue;
            }
            // GNU R's inline `cex` sets the current scale but not `par("cex")`, which titles,
            // axes and text size from.
            if name == "cex" {
                match par_positive(arg.value, "cex") {
                    Ok(cex) => device.pars.inline_cex = cex,
                    Err(failure) => {
                        outcome = Err(failure);
                        break;
                    }
                }
                continue;
            }
            if let Err(failure) = set_par(device, &name, arg.value, &mut warnings) {
                outcome = Err(failure);
                break;
            }
        }
        let result = outcome.and_then(|()| action(device));
        device.pars = saved;
        result
    });
    for warning in warnings {
        call.warning(warning)?;
    }
    result
}

/// A region of the current figure in device inches: the inner region (unit 7), the figure
/// (8) or the plot region (17), as `grconvertX` numbers them.
fn region_rect(device: &Device, unit: i32) -> Rect {
    let [width, height] = device.size();
    Rect {
        x0: to_ndc(device, 0.0, unit, false) * width,
        x1: to_ndc(device, 1.0, unit, false) * width,
        y0: to_ndc(device, 0.0, unit, true) * height,
        y1: to_ndc(device, 1.0, unit, true) * height,
    }
}

fn device_rect(device: &Device) -> Rect {
    Rect {
        x0: 0.0,
        x1: device.size()[0],
        y0: 0.0,
        y1: device.size()[1],
    }
}

/// Where drawing is clipped: the region `clip()` set, or else the plot region, the figure or
/// the whole device as `xpd` is `FALSE`, `TRUE` or `NA`.
fn clip_rect(device: &mut Device) -> Rect {
    match device.clip {
        Some((clip, xpd)) if xpd == device.pars.xpd => return clip,
        Some(_) => device.clip = None,
        None => {}
    }
    match device.pars.xpd {
        0 => region_rect(device, 17),
        1 => region_rect(device, 8),
        _ => device_rect(device),
    }
}

/// User coordinates to device inches on one axis, which is linear in the coordinate, or in
/// its logarithm on a log axis.
#[derive(Clone, Copy)]
struct UserAxis {
    origin: f64,
    scale: f64,
    log: bool,
}

impl UserAxis {
    fn inches(self, value: f64) -> f64 {
        let value = if self.log { value.log10() } else { value };
        self.origin + self.scale * value
    }

    fn user(self, inches: f64) -> f64 {
        let value = (inches - self.origin) / self.scale;
        if self.log { 10f64.powf(value) } else { value }
    }
}

fn user_axes(device: &Device) -> [UserAxis; 2] {
    [false, true].map(|vertical| {
        let frames = axis_frames(device, vertical);
        let ndc = |fraction: f64| {
            lerp(
                frames.inner,
                lerp(frames.figure, lerp(frames.window, fraction)),
            )
        };
        let size = device.size()[usize::from(vertical)];
        let [low, high] = frames.usr;
        let (start, end) = (ndc(0.0) * size, ndc(1.0) * size);
        let scale = (end - start) / (high - low);
        UserAxis {
            origin: start - scale * low,
            scale,
            log: frames.log,
        }
    })
}

/// The coordinate in inches, across side `side`, of margin line `line`: lines count outwards
/// from the plot region, or from the inner region in the outer margins.
fn margin_line(device: &Device, side: i32, line: f64, outer: bool) -> f64 {
    let region = region_rect(device, if outer { 7 } else { 17 });
    let step = device.pars.mex * device.line_inches();
    match side {
        1 => region.y0 - line * step,
        2 => region.x0 - line * step,
        3 => region.y1 + line * step,
        _ => region.x1 + line * step,
    }
}

/// The coordinate in inches along side `side` of `at`, in user coordinates, or as a fraction
/// of the inner region in the outer margins.
fn along_side(device: &Device, side: i32, at: f64, outer: bool) -> f64 {
    let horizontal = side % 2 == 1;
    if outer {
        let inner = region_rect(device, 7);
        return if horizontal {
            lerp([inner.x0, inner.x1], at)
        } else {
            lerp([inner.y0, inner.y1], at)
        };
    }
    let [x, y] = user_axes(device);
    if horizontal {
        x.inches(at)
    } else {
        y.inches(at)
    }
}

/// What base graphics draws, in inches from the device's bottom-left corner, before it goes
/// through the engine.
enum Shape {
    /// A polyline, or a polygon when `closed`. An open path is never filled.
    Path {
        points: Vec<[f64; 2]>,
        closed: bool,
        fill: Colour,
        stroke: Option<Stroke>,
    },
    Circle {
        centre: [f64; 2],
        radius: f64,
        fill: Colour,
        stroke: Option<Stroke>,
    },
}

/// Draws `shape`, in inches from the device's bottom-left corner, through the engine, clipped
/// to `clip`.
fn push_shape(device: &mut Device, clip: Rect, shape: Shape) -> R<()> {
    let dd = device.dd;
    let [x0, y0] = device.to_device([clip.x0, clip.y0]);
    let [x1, y1] = device.to_device([clip.x1, clip.y1]);
    // SAFETY: base graphics' state lives as long as its device.
    unsafe {
        engine::set_clip(x0, y0, x1, y1, dd)?;
        match shape {
            Shape::Path {
                points,
                closed,
                fill,
                stroke,
            } => {
                let mut gc = shape_context(device, stroke.as_ref(), fill);
                let (x, y): (Vec<f64>, Vec<f64>) = points
                    .iter()
                    .map(|point| {
                        let [x, y] = device.to_device(*point);
                        (x, y)
                    })
                    .unzip();
                if closed {
                    engine::polygon(&x, &y, &mut gc, dd)
                } else {
                    engine::polyline(&x, &y, &gc, dd)
                }
            }
            Shape::Circle {
                centre,
                radius,
                fill,
                stroke,
            } => {
                let mut gc = shape_context(device, stroke.as_ref(), fill);
                let [x, y] = device.to_device(centre);
                engine::circle(x, y, radius / device.unit_inches(), &mut gc, dd)
            }
        }
    }
}

/// Draws a rectangle with corners in inches through the engine's rectangle primitive, as GNU
/// R's `rect()` does, so a device renders it with its own rectangle callback.
fn push_rect(
    device: &mut Device,
    clip: Rect,
    [x0, y0, x1, y1]: [f64; 4],
    fill: Colour,
    stroke: Option<&Stroke>,
) -> R<()> {
    let dd = device.dd;
    let [clip_x0, clip_y0] = device.to_device([clip.x0, clip.y0]);
    let [clip_x1, clip_y1] = device.to_device([clip.x1, clip.y1]);
    let [x0, y0] = device.to_device([x0, y0]);
    let [x1, y1] = device.to_device([x1, y1]);
    let mut gc = shape_context(device, stroke, fill);
    // SAFETY: base graphics' state lives as long as its device.
    unsafe {
        engine::set_clip(clip_x0, clip_y0, clip_x1, clip_y1, dd)?;
        engine::rect(x0, y0, x1, y1, &mut gc, dd)
    }
}

/// The engine's graphics context for a shape: base graphics numbers line ends and joins from
/// 0, the engine from 1.
fn shape_context(device: &Device, stroke: Option<&Stroke>, fill: Colour) -> GEContext {
    let mut gc = GEContext::new();
    gc.fill = fill as c_int;
    gc.lineheight = device.pars.lheight;
    match stroke {
        Some(stroke) => {
            gc.col = stroke.colour as c_int;
            gc.lwd = stroke.lwd;
            gc.lty = stroke.lty as c_int;
            gc.lend = stroke.lend + 1;
            gc.ljoin = stroke.ljoin + 1;
            gc.lmitre = stroke.lmitre;
        }
        None => gc.col = TRANSPARENT_WHITE as c_int,
    }
    gc.set_family(&device.pars.family);
    gc
}

fn stroke_with(pars: &Pars, colour: Colour, lty: u32, lwd: f64) -> Stroke {
    Stroke {
        colour,
        lwd,
        lty,
        lend: pars.lend,
        ljoin: pars.ljoin,
        lmitre: pars.lmitre,
    }
}

fn par_stroke(pars: &Pars, colour: Colour) -> Stroke {
    stroke_with(pars, colour, pars.lty, pars.lwd)
}

fn push_line(device: &mut Device, clip: Rect, points: Vec<[f64; 2]>, stroke: Stroke) -> R<()> {
    if points.len() >= 2 {
        push_shape(
            device,
            clip,
            Shape::Path {
                points,
                closed: false,
                fill: TRANSPARENT_WHITE,
                stroke: Some(stroke),
            },
        )?;
    }
    Ok(())
}

/// Records the lines of a label anchored at `anchor`. `hadj` places the anchor along each
/// line, 0 at its start and 1 at its end; `yadj` places it across the block of lines, 0 on
/// the last line's baseline and 1 at the top of the first line's capitals, and when it is
/// not finite the engine centres the label on its glyphs' own extent.
#[allow(clippy::too_many_arguments)]
fn push_text(
    device: &mut Device,
    clip: Rect,
    anchor: [f64; 2],
    lines: &[String],
    rotation: f64,
    hadj: f64,
    yadj: f64,
    cex: f64,
    font: i32,
    colour: Colour,
) -> R<()> {
    let dd = device.dd;
    let [x0, y0] = device.to_device([clip.x0, clip.y0]);
    let [x1, y1] = device.to_device([clip.x1, clip.y1]);
    let mut gc = shape_context(device, None, TRANSPARENT_WHITE);
    gc.col = colour as c_int;
    gc.ps = f64::from(device.pars.ps);
    gc.cex = cex;
    gc.fontface = font;
    gc.lineheight = device.pars.lheight;
    let [x, y] = device.to_device(anchor);
    // SAFETY: base graphics' state lives as long as its device.
    unsafe {
        engine::set_clip(x0, y0, x1, y1, dd)?;
        engine::text(x, y, &lines.join("\n"), hadj, yadj, rotation, &gc, dd)
    }
}

/// Records `label` like [`push_text`], laying a plotmath expression out with the plotmath
/// port, which centres it vertically when `yadj` is not finite.
#[allow(clippy::too_many_arguments)]
fn push_label(
    device: &mut Device,
    clip: Rect,
    anchor: [f64; 2],
    label: &Label,
    rotation: f64,
    hadj: f64,
    yadj: f64,
    cex: f64,
    font: i32,
    colour: Colour,
) -> R<()> {
    let expression = match label {
        Label::Lines(lines) => {
            let lines: Vec<String> = lines
                .iter()
                .map(|line| line.in_face(font).into_owned())
                .collect();
            return push_text(
                device, clip, anchor, &lines, rotation, hadj, yadj, cex, font, colour,
            );
        }
        Label::Math(expression) => *expression,
    };
    let dd = device.dd;
    let [x0, y0] = device.to_device([clip.x0, clip.y0]);
    let [x1, y1] = device.to_device([clip.x1, clip.y1]);
    let mut gc = text_context(device, cex, font);
    gc.col = colour as c_int;
    gc.lineheight = device.pars.lheight;
    let [x, y] = device.to_device(anchor);
    // SAFETY: base graphics' state lives as long as its device, and the expression belongs
    // to the protected call being evaluated.
    unsafe {
        engine::set_clip(x0, y0, x1, y1, dd)?;
        engine::math_text(x, y, expression, hadj, yadj, rotation, &gc, dd)
    }
}

/// The width of a label in inches: its widest line, or its plotmath box.
fn label_inches(device: &Device, label: &Label, cex: f64, font: i32) -> R<f64> {
    match label {
        Label::Lines(lines) => {
            let mut widest: f64 = 0.0;
            for line in lines {
                widest = widest.max(text_inches(device, &line.in_face(font), cex, font)?);
            }
            Ok(widest)
        }
        Label::Math(expression) => {
            let gc = text_context(device, cex, font);
            // SAFETY: as in `push_label`.
            unsafe {
                let width = engine::expression_width(*expression, &gc, device.dd)?;
                Ok(engine::from_device_width(width, Unit::Inches, device.dd))
            }
        }
    }
}

/// The height of a label in inches, as `strheight` measures it: for text the ascent of a
/// capital plus a line for each line break, for plotmath its box's height and depth.
fn label_height_inches(device: &Device, label: &Label, cex: f64, font: i32) -> R<f64> {
    match label {
        Label::Lines(lines) if lines.is_empty() => Ok(0.0),
        Label::Lines(lines) => {
            let text: Vec<Cow<'_, str>> = lines.iter().map(|line| line.in_face(font)).collect();
            text_height_inches(device, &text.join("\n"), cex, font)
        }
        Label::Math(expression) => {
            let gc = text_context(device, cex, font);
            // SAFETY: as in `push_label`.
            unsafe {
                let height = engine::expression_height(*expression, &gc, device.dd)?;
                Ok(engine::from_device_height(height, Unit::Inches, device.dd))
            }
        }
    }
}

/// The width of a line of text in inches, measured by the device as GNU R's `GStrWidth` does,
/// so a device with its own fonts (ragg) lays labels out by the glyphs it will draw.
fn text_inches(device: &Device, line: &str, cex: f64, font: i32) -> R<f64> {
    let gc = text_context(device, cex, font);
    // SAFETY: base graphics' state lives as long as its device.
    unsafe {
        let width = engine::str_width(line, &gc, device.dd)?;
        Ok(engine::from_device_width(width, Unit::Inches, device.dd))
    }
}

/// The height of `line` in inches, as `strheight` measures it: the ascent of a capital plus
/// a line for each line break.
fn text_height_inches(device: &Device, line: &str, cex: f64, font: i32) -> R<f64> {
    let gc = text_context(device, cex, font);
    // SAFETY: base graphics' state lives as long as its device.
    unsafe {
        let height = engine::str_height(line, &gc, device.dd)?;
        Ok(engine::from_device_height(height, Unit::Inches, device.dd))
    }
}

/// The context text at expansion `cex` is measured in. Like GNU R, the point size and the
/// expansion stay separate, so a device that rounds the size to whole points does so itself.
fn text_context(device: &Device, cex: f64, font: i32) -> GEContext {
    let mut gc = shape_context(device, None, TRANSPARENT_WHITE);
    gc.ps = f64::from(device.pars.ps);
    gc.cex = cex;
    gc.fontface = font;
    gc
}

/// Places a label in a margin as `mtext` and `axis` do: on line `line` of side `side` at
/// `along` inches, reading parallel to the side unless `las` turns it, with the baseline
/// offset by `ylbias` so the text sits within the line.
#[allow(clippy::too_many_arguments)]
fn push_margin_text(
    device: &mut Device,
    clip: Rect,
    side: i32,
    line: f64,
    outer: bool,
    along: f64,
    label: &Label,
    las: i32,
    hadj: f64,
    padj: f64,
    cex: f64,
    font: i32,
    colour: Colour,
) -> R<()> {
    let bias = device.pars.ylbias;
    let perpendicular = match side {
        1 | 3 => las == 2 || las == 3,
        _ => las == 1 || las == 2,
    };
    let (line, rotation) = match side {
        1 if perpendicular => (line, 90.0),
        1 => (line + 1.0 - bias, 0.0),
        2 if perpendicular => (line, 0.0),
        2 => (line + bias, 90.0),
        3 if perpendicular => (line, 90.0),
        3 => (line + bias, 0.0),
        _ if perpendicular => (line, 0.0),
        _ => (line + 1.0 - bias, 90.0),
    };
    let across = margin_line(device, side, line, outer);
    let anchor = if side % 2 == 1 {
        [along, across]
    } else {
        [across, along]
    };
    push_label(
        device, clip, anchor, label, rotation, hadj, padj, cex, font, colour,
    )
}

/// The elements of a vector argument, recycled: `default` when it is `NULL` or empty.
unsafe fn real_at(value: Sexp, index: usize, default: f64) -> f64 {
    let count = length(value);
    if value == nil() || count == 0 || !values::is_numeric_type(value.kind()) {
        return default;
    }
    interp::arith::real_at(value, index % count)
}

unsafe fn colour_at(value: Sexp, index: usize, default: Colour, background: Colour) -> R<Colour> {
    let count = length(value);
    if value == nil() || count == 0 {
        return Ok(default);
    }
    let index = index % count;
    let zero = match value.kind() {
        SexpType::String => values::string_at(value, index).as_deref() == Some("0"),
        SexpType::Integer | SexpType::Logical | SexpType::Real => {
            interp::arith::real_at(value, index) == 0.0
        }
        _ => false,
    };
    if zero {
        return Ok(background);
    }
    colour_element(value, index)
}

/// A colour for text and axes, where an `NA` element means `default` rather than transparent.
unsafe fn text_colour_at(
    value: Sexp,
    index: usize,
    default: Colour,
    background: Colour,
) -> R<Colour> {
    let count = length(value);
    let missing = count > 0
        && match value.kind() {
            SexpType::Logical | SexpType::Integer => {
                values::ints(value)[index % count] == NA_INTEGER
            }
            SexpType::Real => values::reals(value)[index % count].is_nan(),
            SexpType::String => values::string_at(value, index % count).is_none(),
            _ => false,
        };
    if missing {
        return Ok(default);
    }
    colour_at(value, index, default, background)
}

unsafe fn line_type_at(value: Sexp, index: usize, default: u32) -> R<u32> {
    let count = length(value);
    if value == nil() || count == 0 {
        return Ok(default);
    }
    let index = index % count;
    if value.kind() == SexpType::String {
        let Some(text) = values::string_at(value, index) else {
            return Ok(default);
        };
        if let Some((_, code)) = LINE_TYPES.iter().find(|(name, _)| *name == &*text) {
            return Ok(*code);
        }
        return parse_dash_pattern(&text).map_err(error);
    }
    let number = interp::arith::real_at(value, index);
    if number.is_nan() {
        return Ok(default);
    }
    if number < 0.0 {
        return Err(error("invalid line type"));
    }
    let code = number as usize;
    Ok(if code == 0 {
        LTY_BLANK
    } else {
        LINE_TYPES[(code - 1) % 6 + 1].1
    })
}

/// The plotting symbol at `index` of a `pch` argument.
unsafe fn pch_at(value: Sexp, index: usize, default: &Pch) -> Pch {
    let count = length(value);
    if value == nil() || count == 0 {
        return default.clone();
    }
    let index = index % count;
    if value.kind() == SexpType::String {
        return match values::string_at(value, index) {
            Some(text) => Pch::Text(text.chars().next().map_or_else(String::new, String::from)),
            None => Pch::Code(NA_INTEGER),
        };
    }
    let number = interp::arith::real_at(value, index);
    Pch::Code(if number.is_nan() {
        NA_INTEGER
    } else {
        number as i32
    })
}

unsafe fn reals_of(value: Sexp) -> R<Vec<f64>> {
    if value == nil() {
        return Ok(Vec::new());
    }
    let reals = coerce_vector(value, SexpType::Real)?;
    Ok(values::reals(reals).to_vec())
}

/// The `x` and `y` components of an `xy.coords` list.
unsafe fn xy_of(xy: Sexp) -> R<(Vec<f64>, Vec<f64>)> {
    if xy.kind() != SexpType::List || length(xy) < 2 {
        return Err(error("invalid plotting structure"));
    }
    let x = reals_of(values::list_elt(xy, 0))?;
    let y = reals_of(values::list_elt(xy, 1))?;
    if x.len() != y.len() {
        return Err(error("'x' and 'y' lengths differ in plot.xy()"));
    }
    Ok((x, y))
}

/// Records plotting symbol `pch` centred at `centre`. `size` is half the character height
/// in inches at the symbol's `cex`, from which every symbol is scaled: the circle's radius is
/// 0.375 of it, and the square, triangle and diamond have the circle's area.
#[allow(clippy::too_many_arguments)]
fn push_symbol(
    device: &mut Device,
    clip: Rect,
    centre: [f64; 2],
    pch: &Pch,
    size: f64,
    cex: f64,
    colour: Colour,
    fill: Colour,
    lwd: f64,
) -> R<()> {
    let code = match pch {
        Pch::Text(text) if text == "." => {
            // A 0.01 inch square, but at least a device unit across, so that a dot stays
            // visible on a raster device.
            let scaled = 0.005 * cex * device.pars.cex;
            // SAFETY: base graphics' state lives as long as its device.
            let least = unsafe {
                [
                    engine::from_device_width(0.5, Unit::Inches, device.dd).abs(),
                    engine::from_device_height(0.5, Unit::Inches, device.dd).abs(),
                ]
            };
            let (half_x, half_y) = if scaled > 0.0 {
                (scaled.max(least[0]), scaled.max(least[1]))
            } else {
                (scaled, scaled)
            };
            let [x, y] = centre;
            push_rect(
                device,
                clip,
                [x - half_x, y - half_y, x + half_x, y + half_y],
                colour,
                None,
            )?;
            return Ok(());
        }
        Pch::Text(text) => {
            if text.is_empty() {
                return Ok(());
            }
            let font = device.pars.font;
            push_text(
                device,
                clip,
                centre,
                std::slice::from_ref(text),
                0.0,
                0.5,
                0.5,
                cex * device.pars.cex,
                font,
                colour,
            )?;
            return Ok(());
        }
        Pch::Code(code) => *code,
    };
    if code == NA_INTEGER {
        return Ok(());
    }
    if (32..=127).contains(&code)
        && let Some(character) = char::from_u32(code as u32)
    {
        let pch = Pch::Text(character.to_string());
        push_symbol(device, clip, centre, &pch, size, cex, colour, fill, lwd)?;
        return Ok(());
    }
    // The shapes are GNU R's `GESymbol`, which sizes each symbol in device units.
    let stroke = stroke_with(&device.pars, colour, LTY_SOLID, lwd);
    let mut gc = shape_context(device, Some(&stroke), fill);
    let dd = device.dd;
    let [clip_x0, clip_y0] = device.to_device([clip.x0, clip.y0]);
    let [clip_x1, clip_y1] = device.to_device([clip.x1, clip.y1]);
    let [x, y] = device.to_device(centre);
    let size = size / device.unit_inches();
    // SAFETY: base graphics' state lives as long as its device.
    unsafe {
        engine::set_clip(clip_x0, clip_y0, clip_x1, clip_y1, dd)?;
        engine::symbol(x, y, code, size, &mut gc, dd)
    }
}

/// Half the character height in inches at the parameters' `cex`, the unit symbols scale by.
fn symbol_size(device: &Device) -> f64 {
    device.char_inches()[1] / 2.0 * device.pars.cex
}

/// `plot.xy(xy, type, pch, lty, col, bg, cex, lwd, ...)`.
unsafe fn do_plot_xy(call: &NativeCall<'_>) -> R<Sexp> {
    let pch = call.arg(2);
    if pch.kind() == SexpType::Logical && values::ints(pch).iter().any(|flag| *flag != NA_INTEGER) {
        return Err(error("only NA allowed in logical plotting symbol"));
    }
    let (x, y) = xy_of(call.arg(0))?;
    let kind = values::first_string(call.arg(1))
        .and_then(|kind| kind.chars().next())
        .unwrap_or('p');
    let (lty, col, bg, cex, lwd) = (
        call.arg(3),
        call.arg(4),
        call.arg(5),
        call.arg(6),
        call.arg(7),
    );
    with_inline_pars(call, 8, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let points: Vec<Option<[f64; 2]>> = x
            .iter()
            .zip(&y)
            .map(|(x, y)| {
                let point = [x_axis.inches(*x), y_axis.inches(*y)];
                point.iter().all(|value| value.is_finite()).then_some(point)
            })
            .collect();
        let line_colour = colour_at(col, 0, pars.col, pars.bg)?;
        let line_stroke = stroke_with(
            &pars,
            line_colour,
            line_type_at(lty, 0, pars.lty)?,
            real_at(lwd, 0, pars.lwd),
        );
        // Lines break at missing points.
        let runs = || {
            points
                .split(Option::is_none)
                .filter(|run| run.len() >= 2)
                .map(|run| run.iter().flatten().copied().collect::<Vec<_>>())
        };
        match kind {
            'l' | 'o' => {
                for run in runs() {
                    push_line(device, clip, run, line_stroke)?;
                }
            }
            'b' | 'c' => {
                // Each segment stops short of its points by half a character, which GNU R
                // measures in character heights (`CHARS` units) on both axes.
                let gap = device.char_inches()[1] / 2.0 * pars.cex;
                for run in runs() {
                    for pair in run.windows(2) {
                        let [from, to] = [pair[0], pair[1]];
                        let length = ((to[0] - from[0]).powi(2) + (to[1] - from[1]).powi(2)).sqrt();
                        if length > 2.0 * gap {
                            let unit = [(to[0] - from[0]) / length, (to[1] - from[1]) / length];
                            push_line(
                                device,
                                clip,
                                vec![
                                    [from[0] + gap * unit[0], from[1] + gap * unit[1]],
                                    [to[0] - gap * unit[0], to[1] - gap * unit[1]],
                                ],
                                line_stroke,
                            )?;
                        }
                    }
                }
            }
            's' | 'S' => {
                for run in runs() {
                    let mut steps = Vec::with_capacity(2 * run.len());
                    for pair in run.windows(2) {
                        let [from, to] = [pair[0], pair[1]];
                        steps.push(from);
                        steps.push(if kind == 's' {
                            [to[0], from[1]]
                        } else {
                            [from[0], to[1]]
                        });
                    }
                    if let Some(last) = run.last() {
                        steps.push(*last);
                    }
                    push_line(device, clip, steps, line_stroke)?;
                }
            }
            'h' => {
                let base = y_axis.inches(if pars.ylog {
                    10f64.powf(pars.usr[2])
                } else {
                    0.0
                });
                for (index, point) in points.iter().enumerate() {
                    if let Some(point) = point {
                        let stroke = stroke_with(
                            &pars,
                            colour_at(col, index, pars.col, pars.bg)?,
                            line_type_at(lty, index, pars.lty)?,
                            real_at(lwd, index, pars.lwd),
                        );
                        push_line(device, clip, vec![[point[0], base], *point], stroke)?;
                    }
                }
            }
            _ => {}
        }
        if matches!(kind, 'p' | 'b' | 'o') {
            let size = symbol_size(device);
            for (index, point) in points.iter().enumerate() {
                let Some(point) = point else { continue };
                let colour = colour_at(col, index, pars.col, pars.bg)?;
                let fill = colour_at(bg, index, TRANSPARENT_WHITE, pars.bg)?;
                let symbol_cex = real_at(cex, index, 1.0);
                if !symbol_cex.is_finite() {
                    continue;
                }
                push_symbol(
                    device,
                    clip,
                    *point,
                    &pch_at(pch, index, &pars.pch),
                    size * symbol_cex,
                    symbol_cex,
                    colour,
                    fill,
                    real_at(lwd, index, pars.lwd),
                )?;
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

/// The labels of an axis: `at` formatted together as GNU R prints numbers, or the given labels
/// as text.
unsafe fn axis_labels(labels: Sexp, at: &[f64]) -> R<Option<Vec<Label>>> {
    match labels.kind() {
        SexpType::Logical | SexpType::Nil => {
            if labels != nil() && values::as_logical_scalar(labels) == 0 {
                return Ok(None);
            }
            let settings = interp::format::Settings::current();
            let finite: Vec<f64> = at
                .iter()
                .copied()
                .filter(|value| value.is_finite())
                .collect();
            let format = interp::format::format_real_common(&finite, settings);
            Ok(Some(
                at.iter()
                    .map(|value| {
                        Label::Lines(vec![Line::plain(
                            interp::format::format_real_with(*value, format, "NA")
                                .trim()
                                .to_owned(),
                        )])
                    })
                    .collect(),
            ))
        }
        _ => Ok(Some(labels_of(labels)?)),
    }
}

/// Draws `axis(side, at, labels, tick, line, pos, outer, font, lty, lwd, lwd.ticks, col,
/// col.ticks, hadj, padj, gap.axis, ...)` for ticks `at` in user coordinates.
unsafe fn draw_axis(call: &NativeCall<'_>, side: i32, at: &[f64]) -> R<bool> {
    let labels = axis_labels(call.arg(2), at)?;
    let tick = values::as_logical_scalar(call.arg(3)) != 0;
    let line = values::as_real_scalar(call.arg(4));
    let pos = values::as_real_scalar(call.arg(5));
    let outer = values::as_logical_scalar(call.arg(6)) == 1;
    let (font, lty, lwd, lwd_ticks, col, col_ticks) = (
        call.arg(7),
        call.arg(8),
        call.arg(9),
        call.arg(10),
        call.arg(11),
        call.arg(12),
    );
    let hadj = values::as_real_scalar(call.arg(13));
    let padj = values::as_real_scalar(call.arg(14));
    let gap_axis = values::as_real_scalar(call.arg(15));
    with_inline_pars(call, 16, |device| {
        let pars = device.pars.clone();
        let horizontal = side % 2 == 1;
        // `xaxt = "n"` or `yaxt = "n"`, set globally or inline, suppresses the whole axis.
        if (if horizontal { pars.xaxt } else { pars.yaxt }) == 'n' {
            return Ok(false);
        }
        let [x_axis, y_axis] = user_axes(device);
        let axis = if horizontal { x_axis } else { y_axis };
        let usr = if horizontal {
            [pars.usr[0], pars.usr[1]]
        } else {
            [pars.usr[2], pars.usr[3]]
        };
        let (low, high) = (usr[0].min(usr[1]), usr[0].max(usr[1]));
        let fuzz = 1e-7 * (high - low).abs();
        let logged = |value: f64| if axis.log { value.log10() } else { value };
        let shown: Vec<(usize, f64)> = at
            .iter()
            .enumerate()
            .filter(|(_, value)| {
                let value = logged(**value);
                value.is_finite() && value >= low - fuzz && value <= high + fuzz
            })
            .map(|(index, value)| (index, axis.inches(*value)))
            .collect();
        let clip = device_rect(device);
        let line = if line.is_finite() { line } else { 0.0 };
        // The axis line sits at `pos` in the other axis's user coordinates, or on margin line
        // `line`; labels sit `mgp[2]` lines further out.
        let (axis_across, label_line) = if pos.is_finite() {
            let across = if horizontal {
                y_axis.inches(pos)
            } else {
                x_axis.inches(pos)
            };
            let edge = margin_line(device, side, 0.0, outer);
            let step = pars.mex * device.line_inches();
            let offset = match side {
                1 | 2 => (edge - across) / step,
                _ => (across - edge) / step,
            };
            (across, offset + pars.mgp[1])
        } else {
            (
                margin_line(device, side, line + pars.mgp[2], outer),
                line + pars.mgp[1],
            )
        };
        let axis_colour = text_colour_at(col, 0, pars.fg, pars.bg)?;
        let ticks_colour = text_colour_at(col_ticks, 0, axis_colour, pars.bg)?;
        let axis_lty = line_type_at(lty, 0, pars.lty)?;
        let axis_lwd = real_at(lwd, 0, 1.0);
        let ticks_lwd = real_at(lwd_ticks, 0, axis_lwd);
        let point = |along: f64, across: f64| {
            if horizontal {
                [along, across]
            } else {
                [across, along]
            }
        };
        if tick && let (Some(first), Some(last)) = (shown.first(), shown.last()) {
            if axis_lwd > 0.0 {
                push_line(
                    device,
                    clip,
                    vec![point(first.1, axis_across), point(last.1, axis_across)],
                    stroke_with(&pars, axis_colour, axis_lty, axis_lwd),
                )?;
            }
            // Ticks point outwards for negative `tcl`. `tck`, when set, is a fraction of the
            // plot region instead: above 0.5 of its extent across the axis (a grid), otherwise
            // of its shorter side, so ticks stay short on a wide, flat panel.
            let plot = region_rect(device, 17);
            let length = if pars.tck.is_finite() {
                let (width, height) = (plot.x1 - plot.x0, plot.y1 - plot.y0);
                let extent = if pars.tck <= 0.5 {
                    width.min(height)
                } else if horizontal {
                    height
                } else {
                    width
                };
                pars.tck * extent
            } else {
                pars.tcl * pars.mex * device.line_inches()
            };
            let inwards = match side {
                1 | 2 => length,
                _ => -length,
            };
            if ticks_lwd > 0.0 {
                for (_, along) in &shown {
                    push_line(
                        device,
                        clip,
                        vec![
                            point(*along, axis_across),
                            point(*along, axis_across + inwards),
                        ],
                        stroke_with(&pars, ticks_colour, axis_lty, ticks_lwd),
                    )?;
                }
            }
        }
        let Some(labels) = labels else {
            return Ok(true);
        };
        let perpendicular = match side {
            1 | 3 => pars.las == 2 || pars.las == 3,
            _ => pars.las == 1 || pars.las == 2,
        };
        let hadj = if hadj.is_finite() {
            hadj
        } else if perpendicular {
            if side <= 2 { 1.0 } else { 0.0 }
        } else {
            0.5
        };
        let padj = if padj.is_finite() {
            padj
        } else if perpendicular {
            0.5
        } else {
            0.0
        };
        let label_cex = pars.cex_axis * pars.cex;
        let label_font = values::as_integer_scalar(font);
        let label_font = if label_font == NA_INTEGER || label_font < 1 {
            pars.font_axis
        } else {
            label_font
        };
        // GNU R's `C_axis` draws labels in `col.axis`; `col` colours only the line and ticks.
        let label_colour = pars.col_axis;
        // A label that would come within `gap.axis` widths of "m" of the last one drawn is
        // left out.
        let gap = if gap_axis.is_finite() {
            gap_axis
        } else if perpendicular {
            0.25
        } else {
            1.0
        } * text_inches(device, "m", label_cex, label_font)?;
        let mut last_end = f64::NEG_INFINITY;
        let ascending = shown
            .first()
            .zip(shown.last())
            .is_none_or(|(first, last)| first.1 <= last.1);
        let mut ordered = shown.clone();
        if !ascending {
            ordered.reverse();
        }
        for (index, along) in ordered {
            let Some(label) = labels.get(index % labels.len().max(1)) else {
                continue;
            };
            if label.is_empty() {
                continue;
            }
            let extent = match label {
                Label::Lines(lines) if perpendicular => {
                    1.2 * f64::from(pars.ps) * label_cex / 72.0 * lines.len() as f64
                }
                Label::Math(_) if perpendicular => {
                    label_height_inches(device, label, label_cex, label_font)?
                }
                _ => label_inches(device, label, label_cex, label_font)?,
            };
            let start = along - extent * if perpendicular { 0.5 } else { hadj };
            if start < last_end + gap {
                continue;
            }
            last_end = start + extent;
            push_margin_text(
                device,
                clip,
                side,
                label_line,
                outer,
                along,
                label,
                pars.las,
                hadj,
                padj,
                label_cex,
                label_font,
                label_colour,
            )?;
        }
        Ok(true)
    })
}

/// `box(which, lty, ...)`: the outline of the plot region, figure, inner region or device,
/// with the sides `bty` selects for the plot region.
unsafe fn do_box(call: &NativeCall<'_>) -> R<Sexp> {
    let which = values::as_integer_scalar(call.arg(0));
    let lty = call.arg(1);
    with_inline_pars(call, 2, |device| {
        let pars = device.pars.clone();
        let colour = inline_par(call, "col")
            .map_or(Ok(pars.fg), |value| colour_at(value, 0, pars.fg, pars.bg))?;
        let stroke = stroke_with(&pars, colour, line_type_at(lty, 0, pars.lty)?, pars.lwd);
        let region = match which {
            1 => region_rect(device, 17),
            2 => region_rect(device, 8),
            3 => region_rect(device, 7),
            4 => device_rect(device),
            _ => return Err(error("invalid 'which' argument")),
        };
        let clip = device_rect(device);
        let corners = [
            [region.x0, region.y0],
            [region.x1, region.y0],
            [region.x1, region.y1],
            [region.x0, region.y1],
        ];
        let [bottom_left, bottom_right, top_right, top_left] = corners;
        let bty = if which == 1 { pars.bty } else { 'o' };
        let path: Option<(Vec<[f64; 2]>, bool)> = match bty {
            'o' => Some((corners.to_vec(), true)),
            'l' => Some((vec![top_left, bottom_left, bottom_right], false)),
            '7' => Some((vec![top_left, top_right, bottom_right], false)),
            'c' => Some((vec![top_right, top_left, bottom_left, bottom_right], false)),
            'u' => Some((vec![top_left, bottom_left, bottom_right, top_right], false)),
            ']' => Some((vec![top_left, top_right, bottom_right, bottom_left], false)),
            _ => None,
        };
        if let Some((points, closed)) = path {
            push_shape(
                device,
                clip,
                Shape::Path {
                    points,
                    closed,
                    fill: TRANSPARENT_WHITE,
                    stroke: Some(stroke),
                },
            )?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// The label of an annotation argument, or `None` when there is none: the first element of
/// an expression vector, or every string's lines in turn.
unsafe fn annotation(value: Sexp) -> R<Option<Label>> {
    if value == nil() || length(value) == 0 {
        return Ok(None);
    }
    let mut lines = Vec::new();
    for label in labels_of(value)? {
        match label {
            Label::Math(_) => return Ok(Some(label)),
            Label::Lines(more) => lines.extend(more),
        }
    }
    Ok((!lines.is_empty()).then_some(Label::Lines(lines)))
}

/// `title(main, sub, xlab, ylab, line, outer, ...)`.
unsafe fn do_title(call: &NativeCall<'_>) -> R<Sexp> {
    let main = annotation(call.arg(0))?;
    let sub = annotation(call.arg(1))?;
    let xlab = annotation(call.arg(2))?;
    let ylab = annotation(call.arg(3))?;
    let line = values::as_real_scalar(call.arg(4));
    let outer = values::as_logical_scalar(call.arg(5)) == 1;
    with_inline_pars(call, 6, |device| {
        let pars = device.pars.clone();
        // GNU R clips titles to at least the figure region, and outer titles to the device.
        let clip = if outer || !matches!(pars.xpd, 0 | 1) {
            device_rect(device)
        } else {
            region_rect(device, 8)
        };
        let region = region_rect(device, if outer { 7 } else { 17 });
        let along_x = lerp([region.x0, region.x1], pars.adj);
        let along_y = lerp([region.y0, region.y1], pars.adj);
        if let Some(label) = main {
            let cex = pars.cex_main * pars.cex;
            // GNU R sets a main title's lines from line `line` of the top margin, bottom
            // aligned, or centres them on the margin's middle line when `line` is not given.
            let (position, yadj) = if line.is_finite() {
                (line, 0.0)
            } else {
                let margin = if outer {
                    device.outer_inches()[2]
                } else {
                    device.margin_inches()[2]
                };
                (margin / 2.0 / (device.pars.mex * device.line_inches()), 0.5)
            };
            match &label {
                Label::Math(_) => {
                    let anchor = [along_x, margin_line(device, 3, position, outer)];
                    push_label(
                        device,
                        clip,
                        anchor,
                        &label,
                        0.0,
                        pars.adj,
                        0.5,
                        cex,
                        pars.font_main,
                        pars.col_main,
                    )?;
                }
                Label::Lines(lines) => {
                    let first = 0.5 * (lines.len() as f64 - 1.0) + position;
                    for (index, line) in lines.iter().enumerate() {
                        let anchor = [along_x, margin_line(device, 3, first - index as f64, outer)];
                        push_text(
                            device,
                            clip,
                            anchor,
                            &[line.in_face(pars.font_main).into_owned()],
                            0.0,
                            pars.adj,
                            yadj,
                            cex,
                            pars.font_main,
                            pars.col_main,
                        )?;
                    }
                }
            }
        }
        if let Some(lines) = sub {
            let at = if line.is_finite() {
                line
            } else {
                pars.mgp[0] + 1.0
            };
            push_margin_text(
                device,
                clip,
                1,
                at,
                outer,
                along_x,
                &lines,
                0,
                pars.adj,
                0.0,
                pars.cex_sub * pars.cex,
                pars.font_sub,
                pars.col_sub,
            )?;
        }
        if let Some(lines) = xlab {
            let at = if line.is_finite() { line } else { pars.mgp[0] };
            push_margin_text(
                device,
                clip,
                1,
                at,
                outer,
                along_x,
                &lines,
                0,
                pars.adj,
                0.0,
                pars.cex_lab * pars.cex,
                pars.font_lab,
                pars.col_lab,
            )?;
        }
        if let Some(lines) = ylab {
            let at = if line.is_finite() { line } else { pars.mgp[0] };
            push_margin_text(
                device,
                clip,
                2,
                at,
                outer,
                along_y,
                &lines,
                0,
                pars.adj,
                0.0,
                pars.cex_lab * pars.cex,
                pars.font_lab,
                pars.col_lab,
            )?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `text(xy, labels, adj, pos, offset, vfont, cex, col, font, ...)`.
unsafe fn do_text(call: &NativeCall<'_>) -> R<Sexp> {
    let (x, y) = xy_of(call.arg(0))?;
    let labels = labels_of(call.arg(1))?;
    let adj = reals_of(call.arg(2))?;
    let pos = call.arg(3);
    let offset = values::as_real_scalar(call.arg(4));
    let (cex, col, font) = (call.arg(6), call.arg(7), call.arg(8));
    with_inline_pars(call, 9, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let count = if labels.is_empty() {
            0
        } else {
            x.len().max(labels.len())
        };
        // GNU R converts the offset from `CHARS` units, which are character heights.
        let char_width = device.char_inches()[1] * pars.cex;
        let offset = if offset.is_finite() { offset } else { 0.5 } * char_width;
        for index in 0..count {
            if x.is_empty() {
                break;
            }
            let point = [
                x_axis.inches(x[index % x.len()]),
                y_axis.inches(y[index % y.len()]),
            ];
            let Some(lines) = labels.get(index % labels.len()) else {
                continue;
            };
            if point.iter().any(|value| !value.is_finite()) || lines.is_empty() {
                continue;
            }
            let label_cex = real_at(cex, index, 1.0);
            let label_cex = if label_cex.is_finite() {
                label_cex
            } else {
                1.0
            } * pars.cex;
            let colour = text_colour_at(col, index, pars.col, pars.bg)?;
            let label_font = real_at(font, index, f64::from(pars.font));
            let label_font = if label_font.is_finite() {
                label_font as i32
            } else {
                pars.font
            };
            let mut hadj = adj
                .first()
                .copied()
                .filter(|value| value.is_finite())
                .unwrap_or(pars.adj);
            let mut yadj = adj.get(1).copied().unwrap_or(f64::NAN);
            let mut anchor = point;
            let position = real_at(pos, index, f64::NAN);
            // GNU R's `C_text` aligns sideways labels on the device's character
            // addressing offset, not on the label's middle.
            if position.is_finite() {
                match position as i32 {
                    1 => {
                        hadj = 0.5;
                        yadj = 1.0 - (0.5 - device.dev().y_char_offset);
                        anchor[1] -= offset;
                    }
                    2 => {
                        hadj = 1.0;
                        yadj = device.dev().y_char_offset;
                        anchor[0] -= offset;
                    }
                    3 => {
                        hadj = 0.5;
                        yadj = 0.0;
                        anchor[1] += offset;
                    }
                    4 => {
                        hadj = 0.0;
                        yadj = device.dev().y_char_offset;
                        anchor[0] += offset;
                    }
                    _ => return Err(error("invalid 'pos' value")),
                }
            }
            push_label(
                device, clip, anchor, lines, pars.srt, hadj, yadj, label_cex, label_font, colour,
            )?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `mtext(text, side, line, outer, at, adj, padj, cex, col, font, ...)`, every argument
/// recycled to the longest.
unsafe fn do_mtext(call: &NativeCall<'_>) -> R<Sexp> {
    let labels = labels_of(call.arg(0))?;
    let arguments: Vec<Sexp> = (1..10).map(|index| call.arg(index)).collect();
    let count = arguments
        .iter()
        .map(|value| length(*value))
        .chain([labels.len()])
        .max()
        .unwrap_or(0);
    if labels.is_empty() {
        return Ok(nil());
    }
    with_inline_pars(call, 10, |device| {
        let pars = device.pars.clone();
        // GNU R's `C_mtext` tests the `outer` argument vector itself rather than its value, so
        // every margin label, outer or not, clips to the device.
        let clip = device_rect(device);
        for index in 0..count {
            let Some(lines) = labels.get(index % labels.len()) else {
                continue;
            };
            let side = real_at(arguments[0], index, 3.0) as i32;
            if !(1..=4).contains(&side) {
                return Err(error("invalid 'side' value"));
            }
            let line = real_at(arguments[1], index, 0.0);
            let outer = real_at(arguments[2], index, 0.0) == 1.0;
            let perpendicular = match side {
                1 | 3 => pars.las == 2 || pars.las == 3,
                _ => pars.las == 1 || pars.las == 2,
            };
            // A missing `adj` defaults by orientation, as GNU R's `ComputeAdjValue` does: text
            // reading away from the plot starts at it, and parallel text centres.
            let adj = real_at(arguments[4], index, f64::NAN);
            let adj = if adj.is_finite() {
                adj
            } else {
                match (pars.las, side) {
                    (1, 2) | (2, 1 | 2) | (3, 1) => 1.0,
                    (1, 4) | (2, 3 | 4) | (3, 3) => 0.0,
                    _ => 0.5,
                }
            };
            // A missing `at` follows `adj` along a side the text runs parallel to and centres
            // on one it stands perpendicular to (`ComputeAtValue`).
            let at = real_at(arguments[3], index, f64::NAN);
            let fraction = if perpendicular { 0.5 } else { adj };
            let along = if at.is_finite() {
                along_side(device, side, at, outer)
            } else if outer {
                let region = region_rect(device, 7);
                if side % 2 == 1 {
                    lerp([region.x0, region.x1], fraction)
                } else {
                    lerp([region.y0, region.y1], fraction)
                }
            } else {
                // GNU R interpolates `usr` here, so the label follows the window user
                // coordinates go through, not a plot region changed since `plot.window`.
                let [x_axis, y_axis] = user_axes(device);
                let (axis, usr) = if side % 2 == 1 {
                    (x_axis, [pars.usr[0], pars.usr[1]])
                } else {
                    (y_axis, [pars.usr[2], pars.usr[3]])
                };
                axis.origin + axis.scale * lerp(usr, fraction)
            };
            let padj = real_at(arguments[5], index, f64::NAN);
            let padj = if padj.is_finite() {
                padj
            } else if perpendicular {
                0.5
            } else {
                0.0
            };
            // Unlike other text, a margin label ignores the shrinking `mfrow` and `mfcol`
            // apply through `par("cex")`.
            let cex = real_at(arguments[6], index, 1.0);
            let cex = if cex.is_finite() {
                cex
            } else {
                pars.inline_cex
            };
            let colour = text_colour_at(arguments[7], index, pars.col, pars.bg)?;
            let font = real_at(arguments[8], index, f64::from(pars.font));
            let font = if font.is_finite() {
                font as i32
            } else {
                pars.font
            };
            push_margin_text(
                device, clip, side, line, outer, along, lines, pars.las, adj, padj, cex, font,
                colour,
            )?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `rect(xleft, ybottom, xright, ytop, col, border, lty, lwd, ...)`.
unsafe fn do_rect(call: &NativeCall<'_>) -> R<Sexp> {
    let corners: Vec<Vec<f64>> = (0..4)
        .map(|index| reals_of(call.arg(index)))
        .collect::<R<_>>()?;
    let (col, border, lty, lwd) = (call.arg(4), call.arg(5), call.arg(6), call.arg(7));
    let count = if corners.iter().any(Vec::is_empty) {
        0
    } else {
        corners.iter().map(Vec::len).max().unwrap_or(0)
    };
    with_inline_pars(call, 8, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        for index in 0..count {
            let value = |which: usize| corners[which][index % corners[which].len()];
            let (x0, x1) = (x_axis.inches(value(0)), x_axis.inches(value(2)));
            let (y0, y1) = (y_axis.inches(value(1)), y_axis.inches(value(3)));
            if [x0, x1, y0, y1].iter().any(|value| !value.is_finite()) {
                continue;
            }
            let fill = colour_at(col, index, TRANSPARENT_WHITE, pars.bg)?;
            let outline = colour_at(border, index, pars.fg, pars.bg)?;
            let stroke = stroke_with(
                &pars,
                outline,
                line_type_at(lty, index, pars.lty)?,
                real_at(lwd, index, pars.lwd),
            );
            push_rect(device, clip, [x0, y0, x1, y1], fill, Some(&stroke))?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `polygon(x, y, col, border, lty, ...)`: missing points separate polygons, which take the
/// colours in turn.
unsafe fn do_polygon(call: &NativeCall<'_>) -> R<Sexp> {
    let x = reals_of(call.arg(0))?;
    let y = reals_of(call.arg(1))?;
    let (col, border, lty) = (call.arg(2), call.arg(3), call.arg(4));
    with_inline_pars(call, 5, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let points: Vec<Option<[f64; 2]>> = x
            .iter()
            .zip(&y)
            .map(|(x, y)| {
                let point = [x_axis.inches(*x), y_axis.inches(*y)];
                point.iter().all(|value| value.is_finite()).then_some(point)
            })
            .collect();
        for (index, run) in points
            .split(Option::is_none)
            .filter(|run| !run.is_empty())
            .enumerate()
        {
            let fill = colour_at(col, index, TRANSPARENT_WHITE, pars.bg)?;
            let outline = colour_at(border, index, pars.fg, pars.bg)?;
            let stroke = stroke_with(
                &pars,
                outline,
                line_type_at(lty, index, pars.lty)?,
                pars.lwd,
            );
            push_shape(
                device,
                clip,
                Shape::Path {
                    points: run.iter().flatten().copied().collect(),
                    closed: true,
                    fill,
                    stroke: Some(stroke),
                },
            )?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `path(x, y, lengths, rule, col, border, lty, ...)`: the subpaths drawn as polygons.
unsafe fn do_path(call: &NativeCall<'_>) -> R<Sexp> {
    let x = reals_of(call.arg(0))?;
    let y = reals_of(call.arg(1))?;
    let lengths = reals_of(call.arg(2))?;
    let (col, border, lty) = (call.arg(4), call.arg(5), call.arg(6));
    with_inline_pars(call, 7, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let fill = colour_at(col, 0, TRANSPARENT_WHITE, pars.bg)?;
        let outline = colour_at(border, 0, pars.fg, pars.bg)?;
        let stroke = stroke_with(&pars, outline, line_type_at(lty, 0, pars.lty)?, pars.lwd);
        let mut start = 0usize;
        for length in lengths {
            let end = (start + length.max(0.0) as usize).min(x.len()).min(y.len());
            let points: Vec<[f64; 2]> = (start..end)
                .map(|index| [x_axis.inches(x[index]), y_axis.inches(y[index])])
                .filter(|point| point.iter().all(|value| value.is_finite()))
                .collect();
            start = end;
            if points.is_empty() {
                continue;
            }
            push_shape(
                device,
                clip,
                Shape::Path {
                    points,
                    closed: true,
                    fill,
                    stroke: Some(stroke),
                },
            )?;
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `segments(x0, y0, x1, y1, col, lty, lwd, ...)` and `arrows(x0, y0, x1, y1, length, angle,
/// code, col, lty, lwd, ...)`, whose heads are `length` inches long at `angle` degrees to the
/// shaft, at the start (code 1), the end (2) or both (3).
unsafe fn draw_segments(call: &NativeCall<'_>, arrows: bool) -> R<Sexp> {
    let ends: Vec<Vec<f64>> = (0..4)
        .map(|index| reals_of(call.arg(index)))
        .collect::<R<_>>()?;
    let (head_length, angle, code, style) = if arrows {
        (
            values::as_real_scalar(call.arg(4)),
            values::as_real_scalar(call.arg(5)),
            values::as_integer_scalar(call.arg(6)),
            7,
        )
    } else {
        (0.0, 0.0, 0, 4)
    };
    let (col, lty, lwd) = (call.arg(style), call.arg(style + 1), call.arg(style + 2));
    let count = if ends.iter().any(Vec::is_empty) {
        0
    } else {
        ends.iter().map(Vec::len).max().unwrap_or(0)
    };
    with_inline_pars(call, style + 3, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        for index in 0..count {
            let value = |which: usize| ends[which][index % ends[which].len()];
            let from = [x_axis.inches(value(0)), y_axis.inches(value(1))];
            let to = [x_axis.inches(value(2)), y_axis.inches(value(3))];
            if from.iter().chain(&to).any(|value| !value.is_finite()) {
                continue;
            }
            let stroke = stroke_with(
                &pars,
                colour_at(col, index, pars.col, pars.bg)?,
                line_type_at(lty, index, pars.lty)?,
                real_at(lwd, index, pars.lwd),
            );
            push_line(device, clip, vec![from, to], stroke)?;
            if !arrows {
                continue;
            }
            let shaft = [to[0] - from[0], to[1] - from[1]];
            if shaft[0].hypot(shaft[1]) < 1e-3 {
                continue;
            }
            let direction = shaft[1].atan2(shaft[0]);
            let spread = angle.to_radians();
            let head = |tip: [f64; 2], pointing: f64| {
                let back = pointing + std::f64::consts::PI;
                vec![
                    [
                        tip[0] + head_length * (back + spread).cos(),
                        tip[1] + head_length * (back + spread).sin(),
                    ],
                    tip,
                    [
                        tip[0] + head_length * (back - spread).cos(),
                        tip[1] + head_length * (back - spread).sin(),
                    ],
                ]
            };
            if code & 1 != 0 {
                push_line(
                    device,
                    clip,
                    head(from, direction + std::f64::consts::PI),
                    stroke,
                )?;
            }
            if code & 2 != 0 {
                push_line(device, clip, head(to, direction), stroke)?;
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

unsafe fn do_segments(call: &NativeCall<'_>) -> R<Sexp> {
    draw_segments(call, false)
}

unsafe fn do_arrows(call: &NativeCall<'_>) -> R<Sexp> {
    draw_segments(call, true)
}

/// `abline(a, b, h, v, untf, col, lty, lwd, ...)`: lines across the plot region, styled in
/// turn from the colours, line types and widths.
unsafe fn do_abline(call: &NativeCall<'_>) -> R<Sexp> {
    let a = reals_of(call.arg(0))?;
    let b = reals_of(call.arg(1))?;
    let h = reals_of(call.arg(2))?;
    let v = reals_of(call.arg(3))?;
    let untf = values::as_logical_scalar(call.arg(4)) == 1;
    let (col, lty, lwd) = (call.arg(5), call.arg(6), call.arg(7));
    let line = match (a.as_slice(), b.as_slice()) {
        ([], _) => None,
        ([intercept, slope], []) => Some((*intercept, *slope)),
        ([_], []) | ([_, _, _, ..], []) => {
            return Err(error("invalid a=, b= specification"));
        }
        ([intercept, ..], [slope, ..]) => Some((*intercept, *slope)),
    };
    with_inline_pars(call, 8, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let mut index = 0usize;
        let mut next_stroke = |pars: &Pars| -> R<Stroke> {
            let stroke = stroke_with(
                pars,
                colour_at(col, index, pars.col, pars.bg)?,
                line_type_at(lty, index, pars.lty)?,
                real_at(lwd, index, pars.lwd),
            );
            index += 1;
            Ok(stroke)
        };
        let x_inches = |value: f64| x_axis.origin + x_axis.scale * value;
        let y_inches = |value: f64| y_axis.origin + y_axis.scale * value;
        if let Some((intercept, slope)) = line {
            let stroke = next_stroke(&pars)?;
            let [x0, x1] = [pars.usr[0], pars.usr[1]];
            // Without `untf`, the line is straight in the plot's (possibly logged)
            // coordinates; with it, straight in the data's, so drawn as a curve.
            let points: Vec<[f64; 2]> = if !untf || (!pars.xlog && !pars.ylog) {
                [x0, x1]
                    .iter()
                    .map(|x| [x_inches(*x), y_inches(intercept + slope * x)])
                    .collect()
            } else {
                (0..=100)
                    .map(|step| {
                        let plot_x = lerp([x0, x1], f64::from(step) / 100.0);
                        let data_x = if pars.xlog {
                            10f64.powf(plot_x)
                        } else {
                            plot_x
                        };
                        let data_y = intercept + slope * data_x;
                        let plot_y = if pars.ylog { data_y.log10() } else { data_y };
                        [x_inches(plot_x), y_inches(plot_y)]
                    })
                    .filter(|point| point.iter().all(|value| value.is_finite()))
                    .collect()
            };
            push_line(device, clip, points, stroke)?;
        }
        for value in h {
            let stroke = next_stroke(&pars)?;
            let y = y_axis.inches(value);
            if y.is_finite() {
                let points = vec![[x_inches(pars.usr[0]), y], [x_inches(pars.usr[1]), y]];
                push_line(device, clip, points, stroke)?;
            }
        }
        for value in v {
            let stroke = next_stroke(&pars)?;
            let x = x_axis.inches(value);
            if x.is_finite() {
                let points = vec![[x, y_inches(pars.usr[2])], [x, y_inches(pars.usr[3])]];
                push_line(device, clip, points, stroke)?;
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `.filled.contour(x, y, z, levels, col)`: fills the band between each pair of adjacent
/// levels in every grid cell with that band's colour, clipped to the plot region.
unsafe fn do_filled_contour(call: &NativeCall<'_>) -> R<Sexp> {
    let x = reals_of(call.arg(0))?;
    let y = reals_of(call.arg(1))?;
    if x.len() < 2 || y.len() < 2 {
        return Err(error("insufficient 'x' or 'y' values"));
    }
    let matrix = call.arg(2);
    if values::dims(matrix).as_deref() != Some(&[x.len(), y.len()][..]) {
        return Err(error("dimension mismatch"));
    }
    let z = reals_of(matrix)?;
    let levels = reals_of(call.arg(3))?;
    if levels.is_empty() {
        return Err(error("no contour values"));
    }
    let col = call.arg(4);
    let ascending = |values: &[f64]| {
        values[0].is_finite()
            && values
                .windows(2)
                .all(|pair| pair[1].is_finite() && pair[1] > pair[0])
    };
    if !ascending(&x) || !ascending(&y) {
        return Err(error("invalid x / y values or limits"));
    }
    if !ascending(&levels) {
        return Err(error("invalid contour levels: must be strictly increasing"));
    }
    let colours: Vec<Colour> = (0..length(col).max(1))
        .map(|index| colour_at(col, index, TRANSPARENT_WHITE, TRANSPARENT_WHITE))
        .collect::<R<_>>()?;
    with_plot(|device| {
        let saved_xpd = device.pars.xpd;
        device.pars.xpd = 0;
        let clip = clip_rect(device);
        device.pars.xpd = saved_xpd;
        let [x_axis, y_axis] = user_axes(device);
        let rows = x.len();
        let mut corners = Vec::with_capacity(8);
        for i in 1..rows {
            for j in 1..y.len() {
                let cell = [
                    z[i - 1 + (j - 1) * rows],
                    z[i + (j - 1) * rows],
                    z[i - 1 + j * rows],
                    z[i + j * rows],
                ];
                for band in 1..levels.len() {
                    let (low, high) = (levels[band - 1], levels[band]);
                    corners.clear();
                    let [z11, z21, z12, z22] = cell;
                    let (x1, x2, y1, y2) = (x[i - 1], x[i], y[j - 1], y[j]);
                    band_cut_points(low, high, [x1, y1, z11], [x2, z21], false, &mut corners);
                    band_cut_points(low, high, [y1, x2, z21], [y2, z22], true, &mut corners);
                    band_cut_points(low, high, [x2, y2, z22], [x1, z12], false, &mut corners);
                    band_cut_points(low, high, [y2, x1, z12], [y1, z11], true, &mut corners);
                    if corners.len() > 2 {
                        let points = corners
                            .iter()
                            .map(|[x, y]| [x_axis.inches(*x), y_axis.inches(*y)])
                            .collect();
                        push_shape(
                            device,
                            clip,
                            Shape::Path {
                                points,
                                closed: true,
                                fill: colours[(band - 1) % colours.len()],
                                stroke: None,
                            },
                        )?;
                    }
                }
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

/// The corners of one band's polygon along one side of a grid cell, from `[a1, b, z1]` to
/// `[a2, z2]` where `a` varies along the side and `b` is fixed: the side's start when it lies
/// in the band and the points where the side crosses the band's edges. `swapped` sides run
/// along y. Infinite values put the crossing at the far corner. GNU R's `FindCutPoints`.
fn band_cut_points(
    low: f64,
    high: f64,
    [a1, b, z1]: [f64; 3],
    [a2, z2]: [f64; 2],
    swapped: bool,
    corners: &mut Vec<[f64; 2]>,
) {
    let mut push = |a: f64| corners.push(if swapped { [b, a] } else { [a, b] });
    if z1 > z2 {
        if z2 > high || z1 < low {
            return;
        }
        if z1 < high {
            push(a1);
        } else if z1 == f64::INFINITY {
            push(a2);
        } else {
            push(a1 + (z1 - high) / (z1 - z2) * (a2 - a1));
        }
        if z2 == f64::NEG_INFINITY {
            push(a1);
        } else if z2 <= low {
            push(a2 - (z2 - low) / (z2 - z1) * (a2 - a1));
        }
    } else if z1 < z2 {
        if z2 < low || z1 > high {
            return;
        }
        if z1 > low {
            push(a1);
        } else if z1 == f64::NEG_INFINITY {
            push(a2);
        } else {
            push(a1 + (z1 - low) / (z1 - z2) * (a2 - a1));
        }
        if z2 == f64::INFINITY {
            push(a1);
        } else if z2 >= high {
            push(a2 - (z2 - high) / (z2 - z1) * (a2 - a1));
        }
    } else if low <= z1 && z1 <= high {
        push(a1);
    }
}

/// `image(x, y, zi, col)`: the cells between the `x` and `y` breaks filled with the colours
/// `zi` indexes from 0; missing indices leave a cell empty.
unsafe fn do_image(call: &NativeCall<'_>) -> R<Sexp> {
    let x = reals_of(call.arg(0))?;
    let y = reals_of(call.arg(1))?;
    let indices = coerce_vector(call.arg(2), SexpType::Integer)?;
    interp::heap().root(indices);
    let col = call.arg(3);
    let columns = x.len().saturating_sub(1);
    let rows = y.len().saturating_sub(1);
    let colours: Vec<Colour> = (0..length(col))
        .map(|index| colour_element(col, index))
        .collect::<R<_>>()?;
    with_inline_pars(call, 4, |device| {
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let cells = values::ints(indices);
        for row in 0..rows {
            for column in 0..columns {
                let Some(&index) = cells.get(column + row * columns) else {
                    continue;
                };
                if index == NA_INTEGER || index < 0 {
                    continue;
                }
                let Some(&fill) = colours.get(index as usize) else {
                    continue;
                };
                let (x0, x1) = (x_axis.inches(x[column]), x_axis.inches(x[column + 1]));
                let (y0, y1) = (y_axis.inches(y[row]), y_axis.inches(y[row + 1]));
                if [x0, x1, y0, y1].iter().any(|value| !value.is_finite()) {
                    continue;
                }
                // Each cell is a device rectangle, as in GNU R, so a device that snaps
                // borderless rectangles to its pixel grid (ragg) leaves no seams.
                push_rect(device, clip, [x0, y0, x1, y1], fill, None)?;
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `rasterImage(image, xleft, ybottom, xright, ytop, angle, interpolate, ...)`: hands the
/// image, its first row at the top, to the device for each rectangle.
unsafe fn do_raster(call: &NativeCall<'_>) -> R<Sexp> {
    let image = call.arg(0);
    let dim = values::get_attr(image, symbols().dim);
    let (rows, columns) = if dim != nil() && length(dim) == 2 {
        let dim = coerce_vector(dim, SexpType::Integer)?;
        (
            values::ints(dim)[0].max(0) as usize,
            values::ints(dim)[1].max(0) as usize,
        )
    } else {
        return Err(error("invalid raster object"));
    };
    let native = image.kind() == SexpType::Integer;
    let mut pixels: Vec<c_uint> = (0..rows * columns)
        .map(|index| {
            if native {
                Ok(values::ints(image)[index] as c_uint)
            } else {
                colour_element(image, index)
            }
        })
        .collect::<R<_>>()?;
    let corners: Vec<Vec<f64>> = (1..5)
        .map(|index| reals_of(call.arg(index)))
        .collect::<R<_>>()?;
    let angles = reals_of(call.arg(5))?;
    let interpolate = values::as_logical_scalar(call.arg(6)) == 1;
    with_inline_pars(call, 7, |device| {
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let count = corners.iter().map(Vec::len).min().unwrap_or(0);
        let gc = shape_context(device, None, TRANSPARENT_WHITE);
        let dd = device.dd;
        let [cx0, cy0] = device.to_device([clip.x0, clip.y0]);
        let [cx1, cy1] = device.to_device([clip.x1, clip.y1]);
        for index in 0..count {
            let bottom_left = [
                x_axis.inches(corners[0][index]),
                y_axis.inches(corners[1][index]),
            ];
            let top_right = [
                x_axis.inches(corners[2][index]),
                y_axis.inches(corners[3][index]),
            ];
            if bottom_left
                .iter()
                .chain(&top_right)
                .any(|value| !value.is_finite())
            {
                continue;
            }
            let [x0, y0] = device.to_device(bottom_left);
            let [x1, y1] = device.to_device(top_right);
            let angle = if angles.is_empty() {
                0.0
            } else {
                angles[index % angles.len()]
            };
            // SAFETY: base graphics' state lives as long as its device.
            unsafe {
                engine::set_clip(cx0, cy0, cx1, cy1, dd)?;
                engine::raster(
                    &mut pixels,
                    columns as c_int,
                    rows as c_int,
                    x0,
                    y0,
                    x1 - x0,
                    y1 - y0,
                    angle,
                    interpolate,
                    &gc,
                    dd,
                )?;
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `contour(x, y, z, levels, labels, labcex, drawlabels, method, vfont, col, lty, lwd, ...)`:
/// the contour lines of each level, each labelled where it is flattest over the label's width
/// unless `drawlabels` is false.
unsafe fn do_contour(call: &NativeCall<'_>) -> R<Sexp> {
    let x = reals_of(call.arg(0))?;
    let y = reals_of(call.arg(1))?;
    let z = reals_of(call.arg(2))?;
    let levels = reals_of(call.arg(3))?;
    let labcex = real_at(call.arg(5), 0, 1.0);
    let draw_labels = values::as_logical_scalar(call.arg(6)) != 0;
    let labels = if !draw_labels {
        Vec::new()
    } else if call.arg(4) == nil() {
        let settings = interp::format::Settings::current();
        levels
            .iter()
            .map(|level| {
                let format = interp::format::format_real_common(&[*level], settings);
                interp::format::format_real_with(*level, format, "NA")
                    .trim()
                    .to_owned()
            })
            .collect()
    } else {
        labels_of(call.arg(4))?
            .iter()
            .map(|label| label.text())
            .collect()
    };
    let (col, lty, lwd) = (call.arg(9), call.arg(10), call.arg(11));
    if x.len() < 2 || y.len() < 2 || z.len() != x.len() * y.len() {
        return Err(error("invalid x / y values or limits"));
    }
    if let Some(index) = levels.iter().position(|level| !level.is_finite()) {
        // GNU R formats the level with C's `%g`, which spells it `-inf`, `inf` or `nan`.
        let level = levels[index];
        let text = if level.is_nan() {
            "nan"
        } else if level > 0.0 {
            "inf"
        } else {
            "-inf"
        };
        return Err(error(format!(
            "non-finite level values: levels[{}] = {text}",
            index + 1
        )));
    }
    with_inline_pars(call, 12, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let grid = Grid {
            x: &x,
            y: &y,
            z: &z,
        };
        let method = values::as_integer_scalar(call.arg(7));
        if !(1..=3).contains(&method) {
            return Err(error("invalid 'method' value"));
        }
        let usr = pars.usr;
        let mut placed: Vec<LabelBox> = Vec::new();
        for (index, level) in levels.iter().enumerate() {
            let colour = colour_at(col, index, pars.col, pars.bg)?;
            let stroke = stroke_with(
                &pars,
                colour,
                line_type_at(lty, index, pars.lty)?,
                real_at(lwd, index, pars.lwd),
            );
            let label = (!labels.is_empty()).then(|| format!(" {} ", labels[index % labels.len()]));
            for line in contour_level(&grid, *level) {
                let points: Vec<[f64; 2]> = line
                    .iter()
                    .map(|(x, y)| [x_axis.inches(*x), y_axis.inches(*y)])
                    .collect();
                let Some(label) = label.as_deref() else {
                    push_line(device, clip, points, stroke)?;
                    continue;
                };
                let width = text_inches(device, label, labcex, 1)?;
                let height = text_height_inches(device, label, labcex, 1)?;
                if width <= 0.0 {
                    continue;
                }
                let [device_width, device_height] = device.size();
                let placement = ContourLabelling {
                    user: &line,
                    inches: &points,
                    usr,
                    width,
                    height,
                    device: [device_width, device_height],
                };
                if method == 1 {
                    let at = if placement.use_start() {
                        0
                    } else {
                        points.len() - 1
                    };
                    push_line(device, clip, points.clone(), stroke)?;
                    push_text(
                        device,
                        clip,
                        points[at],
                        &[label.to_owned()],
                        0.0,
                        0.5,
                        0.5,
                        labcex,
                        1,
                        colour,
                    )?;
                    continue;
                }
                let found = if method == 2 {
                    placement.at_edge(&placed)
                } else {
                    placement.flattest(&placed)
                };
                let (start, range) = found.unwrap_or((0, 0));
                let count = points.len();
                if start > 0 {
                    push_line(device, clip, points[..=start].to_vec(), stroke)?;
                }
                if count > 1 + start + range {
                    push_line(device, clip, points[start + range..].to_vec(), stroke)?;
                }
                if found.is_none() {
                    continue;
                }
                let (from, to) = (points[start], points[start + range]);
                placed.push(placement.corners(from, to));
                let closest_to_end = placement.closest_to_end(start, range);
                let span = (to[0] - from[0]).hypot(to[1] - from[1]);
                let fraction = width / span;
                // The label may not fill the gap the line leaves for it, so GNU R draws the
                // rest of the gap's chord on the side away from the nearest plot edge.
                let gap_end = if closest_to_end {
                    let gap_end = [
                        to[0] - (to[0] - from[0]) * fraction,
                        to[1] - (to[1] - from[1]) * fraction,
                    ];
                    if fraction < 1.0 {
                        push_line(device, clip, vec![from, gap_end], stroke)?;
                    }
                    gap_end
                } else {
                    let gap_end = [
                        from[0] + (to[0] - from[0]) * fraction,
                        from[1] + (to[1] - from[1]) * fraction,
                    ];
                    if fraction < 1.0 {
                        push_line(device, clip, vec![gap_end, to], stroke)?;
                    }
                    gap_end
                };
                let (anchor, toward) = match (line[start].0 < line[start + range].0, closest_to_end)
                {
                    (true, true) => (gap_end, to),
                    (true, false) => (from, gap_end),
                    (false, true) => (to, gap_end),
                    (false, false) => (gap_end, from),
                };
                // GNU R converts radians with 180 / 3.14, not 180 / pi.
                #[allow(clippy::approx_constant)]
                let angle = (180.0 / 3.14) * (toward[1] - anchor[1]).atan2(toward[0] - anchor[0]);
                push_text(
                    device,
                    clip,
                    anchor,
                    &[label.to_owned()],
                    angle,
                    0.0,
                    0.5,
                    labcex,
                    1,
                    colour,
                )?;
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

/// The four corners of a contour label's box, in inches, in GNU R's order: two along the
/// line's start, then two along its end.
type LabelBox = [[f64; 2]; 4];

/// One contour polyline being labelled, the way GNU R's `contour` places labels: its points
/// in user coordinates (which the edge tests compare against `usr`) and in inches, and the
/// label's size in inches.
struct ContourLabelling<'a> {
    user: &'a [(f64, f64)],
    inches: &'a [[f64; 2]],
    usr: [f64; 4],
    width: f64,
    height: f64,
    device: [f64; 2],
}

impl ContourLabelling<'_> {
    fn distance_from_edge(&self, index: usize) -> f64 {
        let (x, y) = self.user[index];
        let usr = self.usr;
        (x - usr[0])
            .min(usr[1] - x)
            .min((y - usr[2]).min(usr[3] - y))
    }

    fn use_start(&self) -> bool {
        self.distance_from_edge(0) < self.distance_from_edge(self.user.len() - 1)
    }

    fn chord(&self, from: usize, to: usize) -> f64 {
        let (a, b) = (self.inches[from], self.inches[to]);
        (b[0] - a[0]).hypot(b[1] - a[1])
    }

    /// The label at whichever end of the line lies nearer a plot edge (method "edge"): the
    /// first run of points from that end whose chord is as long as the label.
    fn at_edge(&self, placed: &[LabelBox]) -> Option<(usize, usize)> {
        let count = self.inches.len();
        let (start, range) = if self.use_start() {
            let mut range = 0;
            let mut distance = 0.0;
            while range + 1 < count && distance < self.width {
                distance = self.chord(0, range + 1);
                range += 1;
            }
            (distance >= self.width).then_some((0, range))?
        } else {
            let mut range = 0;
            let mut distance = 0.0;
            while range + 1 < count && distance < self.width {
                distance = self.chord(count - 2 - range, count - 1);
                range += 1;
            }
            (distance >= self.width).then_some((count - 1 - range, range))?
        };
        self.fits(start, range, placed).then_some((start, range))
    }

    /// The label where the line's gradients vary least over the label's length (method
    /// "flattest"). GNU R accumulates the gradients into a running sum and squares that sum,
    /// not each gradient, and this keeps its choice.
    fn flattest(&self, placed: &[LabelBox]) -> Option<(usize, usize)> {
        let count = self.inches.len();
        let mut best: Option<(f64, usize, usize)> = None;
        for start in 0..count {
            let (mut distance, mut gradient_sum, mut square_sum) = (0.0, 0.0, 0.0);
            let mut range = 0;
            let mut next = start + 1;
            while next + 1 < count && distance < self.width {
                distance = self.chord(start, next);
                let delta_x = self.user[next].0 - self.user[next - 1].0;
                let delta_y = self.user[next].1 - self.user[next - 1].1;
                let delta_x = if delta_x == 0.0 { 1.0 } else { delta_x };
                gradient_sum += delta_y / delta_x;
                square_sum += gradient_sum * gradient_sum;
                next += 1;
                range += 1;
            }
            if distance < self.width {
                break;
            }
            if !self.fits(start, range, placed) {
                continue;
            }
            let samples = range as f64;
            let variance = (square_sum - gradient_sum * gradient_sum / samples) / samples;
            if best.is_none_or(|(lowest, _, _)| variance < lowest) && variance < 9999999.0 {
                best = Some((variance, start, range));
            }
        }
        best.map(|(_, start, range)| (start, range))
    }

    /// Whether a label over `start..=start + range` stays on the device and clear of every
    /// label already placed.
    fn fits(&self, start: usize, range: usize, placed: &[LabelBox]) -> bool {
        let corners = self.corners(self.inches[start], self.inches[start + range]);
        let inside = corners
            .iter()
            .all(|[x, y]| (0.0..=self.device[0]).contains(x) && (0.0..=self.device[1]).contains(y));
        inside && !placed.iter().any(|other| boxes_cross(&corners, other))
    }

    /// GNU R's `FindCorners`: the box along the chord from `from` to `to`, as wide on each
    /// side as the label's height scaled by the chord over the label's width.
    fn corners(&self, from: [f64; 2], to: [f64; 2]) -> LabelBox {
        let ratio = self.height / self.width;
        let offset_y = (to[0] - from[0]) * ratio;
        let offset_x = (to[1] - from[1]) * ratio;
        [
            [from[0] + offset_x, from[1] - offset_y],
            [from[0] - offset_x, from[1] + offset_y],
            [to[0] - offset_x, to[1] + offset_y],
            [to[0] + offset_x, to[1] - offset_y],
        ]
    }

    /// Whether the label's far end (`start + range`) is the one nearer a plot edge, decided
    /// in user coordinates the way GNU R decides it.
    fn closest_to_end(&self, start: usize, range: usize) -> bool {
        let usr = self.usr;
        let (x1, y1) = self.user[start];
        let (x2, y2) = self.user[start + range];
        let dx1 = (x1 - usr[0]).min(usr[1] - x1);
        let dx2 = (usr[1] - x2).min(x2 - usr[0]);
        let (mut closest, mut nearest) = if dx1 < dx2 { (false, dx1) } else { (true, dx2) };
        let dy1 = (y1 - usr[2]).min(usr[3] - y1);
        if closest && dy1 < nearest {
            closest = false;
            nearest = dy1;
        } else if dy1 < nearest {
            nearest = dy1;
        }
        let dy2 = (usr[3] - y2).min(y2 - usr[2]);
        if !closest && dy2 < nearest {
            closest = true;
        }
        closest
    }
}

/// GNU R's `TestLabelIntersection`: whether any edge of one label box meets an edge of the
/// other. It solves each pair of edges as lines and checks both parameters, so a box wholly
/// inside another does not count.
fn boxes_cross(first: &LabelBox, second: &LabelBox) -> bool {
    for i in 0..4 {
        let [ax_, ay_] = first[i];
        let [bx_, by_] = first[(i + 1) % 4];
        for j in 0..4 {
            let [ax, ay] = second[j];
            let [bx, by] = second[(j + 1) % 4];
            let dom = bx_ * by - bx_ * ay - ax_ * by + ax_ * ay - bx * by_ + bx * ay_ + ax * by_
                - ax * ay_;
            let (along_first, along_second) = if dom == 0.0 {
                (-1.0, -1.0)
            } else {
                let along_first =
                    (bx * ay_ - ax * ay_ - ay * bx - ax_ * by + ax_ * ay + by * ax) / dom;
                let along_second = if bx - ax == 0.0 {
                    if by - ay == 0.0 {
                        -1.0
                    } else {
                        (ay_ + (by_ - ay_) * along_first - ay) / (by - ay)
                    }
                } else {
                    (ax_ + (bx_ - ax_) * along_first - ax) / (bx - ax)
                };
                (along_first, along_second)
            };
            if (0.0..=1.0).contains(&along_first) && (0.0..=1.0).contains(&along_second) {
                return true;
            }
        }
    }
    false
}

/// `symbols(x, y, type, data, inches, bg, fg, ...)` for circles (type 1), squares (2) and
/// rectangles (3), sized in user x units, or scaled so the largest is `inches` across.
unsafe fn do_symbols(call: &NativeCall<'_>) -> R<Sexp> {
    let x = reals_of(call.arg(0))?;
    let y = reals_of(call.arg(1))?;
    let kind = values::as_integer_scalar(call.arg(2));
    let data = reals_of(call.arg(3))?;
    let inches = call.arg(4);
    let (bg, fg) = (call.arg(5), call.arg(6));
    with_inline_pars(call, 7, |device| {
        let pars = device.pars.clone();
        let clip = clip_rect(device);
        let [x_axis, y_axis] = user_axes(device);
        let count = x.len().min(y.len());
        let columns = data.len().checked_div(count).unwrap_or(0);
        let largest = data
            .iter()
            .copied()
            .filter(|value| value.is_finite())
            .fold(0.0, f64::max);
        let scale_to = values::as_real_scalar(inches);
        let size_inches = |value: f64| {
            if inches.kind() == SexpType::Logical && values::as_logical_scalar(inches) == 0 {
                value * x_axis.scale.abs()
            } else {
                let target = if scale_to.is_finite() && scale_to > 0.0 {
                    scale_to
                } else {
                    1.0
                };
                if largest > 0.0 {
                    value / largest * target
                } else {
                    0.0
                }
            }
        };
        for index in 0..count {
            let centre = [x_axis.inches(x[index]), y_axis.inches(y[index])];
            if centre.iter().any(|value| !value.is_finite()) {
                continue;
            }
            let fill = colour_at(bg, index, TRANSPARENT_WHITE, pars.bg)?;
            let outline = colour_at(fg, index, pars.col, pars.bg)?;
            let stroke = Some(par_stroke(&pars, outline));
            let datum = |column: usize| {
                data.get(index + column * count)
                    .copied()
                    .unwrap_or(f64::NAN)
            };
            match kind {
                1 if columns >= 1 => push_shape(
                    device,
                    clip,
                    Shape::Circle {
                        centre,
                        radius: size_inches(datum(0)),
                        fill,
                        stroke,
                    },
                )?,
                2 | 3 if columns >= 1 => {
                    let half_width = size_inches(datum(0)) / 2.0;
                    let half_height = if kind == 3 && columns >= 2 {
                        size_inches(datum(1)) / 2.0
                    } else {
                        half_width
                    };
                    push_shape(
                        device,
                        clip,
                        Shape::Path {
                            points: vec![
                                [centre[0] - half_width, centre[1] - half_height],
                                [centre[0] + half_width, centre[1] - half_height],
                                [centre[0] + half_width, centre[1] + half_height],
                                [centre[0] - half_width, centre[1] + half_height],
                            ],
                            closed: true,
                            fill,
                            stroke,
                        },
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    })?;
    Ok(nil())
}

/// `clip(x1, x2, y1, y2)`: clips later drawing to a rectangle in user coordinates until the
/// next plot.
unsafe fn do_clip(call: &NativeCall<'_>) -> R<Sexp> {
    let bounds: Vec<f64> = (0..4)
        .map(|index| values::as_real_scalar(call.arg(index)))
        .collect();
    with_plot(|device| {
        let [x_axis, y_axis] = user_axes(device);
        let (x0, x1) = (x_axis.inches(bounds[0]), x_axis.inches(bounds[1]));
        let (y0, y1) = (y_axis.inches(bounds[2]), y_axis.inches(bounds[3]));
        let xpd = device.pars.xpd;
        device.clip = Some((
            Rect {
                x0: x0.min(x1),
                x1: x0.max(x1),
                y0: y0.min(y1),
                y1: y0.max(y1),
            },
            xpd,
        ));
        Ok(())
    })?;
    Ok(nil())
}

/// `C_erase(col)`: fills the whole device.
unsafe fn do_erase(call: &NativeCall<'_>) -> R<Sexp> {
    let col = call.arg(0);
    with_plot(|device| {
        let fill = colour_at(col, 0, device.pars.bg, device.pars.bg)?;
        let all = device_rect(device);
        push_shape(
            device,
            all,
            Shape::Path {
                points: vec![
                    [all.x0, all.y0],
                    [all.x1, all.y0],
                    [all.x1, all.y1],
                    [all.x0, all.y1],
                ],
                closed: true,
                fill,
                stroke: None,
            },
        )?;
        Ok(())
    })?;
    Ok(nil())
}

/// A colour as GNU R packs it: red in the low byte, then green, blue and alpha.
pub(crate) type Colour = u32;

const TRANSPARENT_WHITE: Colour = 0x00FF_FFFF;
const OPAQUE: u32 = 0xFF;
const MAX_PALETTE: usize = 1024;

const DEFAULT_PALETTE: [&str; 8] = [
    "black", "#DF536B", "#61D04F", "#2297E6", "#28E2E5", "#CD0BBC", "#F5C710", "gray62",
];

thread_local! {
    static PALETTE: RefCell<Vec<Colour>> = RefCell::new(default_palette());
}

fn default_palette() -> Vec<Colour> {
    DEFAULT_PALETTE
        .iter()
        .filter_map(|name| parse_colour_spec(name).ok())
        .collect()
}

fn rgba(red: u32, green: u32, blue: u32, alpha: u32) -> Colour {
    red | (green << 8) | (blue << 16) | (alpha << 24)
}

fn channels(colour: Colour) -> [u32; 4] {
    [
        colour & 0xFF,
        (colour >> 8) & 0xFF,
        (colour >> 16) & 0xFF,
        colour >> 24,
    ]
}

/// A colour intensity in `[0, 1]` as a byte, rounding to nearest.
fn scale_unit(value: f64) -> u32 {
    (255.0 * value + 0.5) as u32
}

fn hex(colour: Colour, with_alpha: bool) -> String {
    let [red, green, blue, alpha] = channels(colour);
    if with_alpha {
        format!("#{red:02X}{green:02X}{blue:02X}{alpha:02X}")
    } else {
        format!("#{red:02X}{green:02X}{blue:02X}")
    }
}

/// How GNU R names a colour it reports: a colour name for an opaque colour that has one,
/// `transparent` for full transparency, and hex digits otherwise.
fn colour_name(colour: Colour) -> String {
    let [.., alpha] = channels(colour);
    match alpha {
        OPAQUE => COLOUR_NAMES
            .iter()
            .find(|(_, value)| *value == colour & 0x00FF_FFFF)
            .map_or_else(|| hex(colour, false), |(name, _)| (*name).to_owned()),
        0 => "transparent".to_owned(),
        _ => hex(colour, true),
    }
}

/// A colour given as hex digits or a name, without palette indices.
pub(crate) fn parse_colour_spec(text: &str) -> Result<Colour, String> {
    if let Some(digits) = text.strip_prefix('#') {
        // The short forms `#RGB` and `#RGBA` arrived in R 4.4.
        let short = interp::system::r_at_least(4, 4) && matches!(digits.len(), 3 | 4);
        let valid = (short || matches!(digits.len(), 6 | 8))
            && digits.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !valid {
            return Err("invalid RGB specification".to_owned());
        }
        if short {
            let nibble =
                |index: usize| 17 * u32::from_str_radix(&digits[index..=index], 16).unwrap_or(0);
            let alpha = if digits.len() == 4 { nibble(3) } else { OPAQUE };
            return Ok(rgba(nibble(0), nibble(1), nibble(2), alpha));
        }
        let byte = |index: usize| u32::from_str_radix(&digits[index..index + 2], 16).unwrap_or(0);
        let alpha = if digits.len() == 8 { byte(6) } else { OPAQUE };
        return Ok(rgba(byte(0), byte(2), byte(4), alpha));
    }
    if text == "NA" || text.eq_ignore_ascii_case("transparent") {
        return Ok(TRANSPARENT_WHITE);
    }
    // Names match ignoring case and spaces, so "Light Goldenrod 2" is lightgoldenrod2.
    let wanted: String = text
        .chars()
        .filter(|character| *character != ' ')
        .collect::<String>()
        .to_ascii_lowercase();
    COLOUR_NAMES
        .iter()
        .find(|(name, _)| *name == wanted)
        .map(|(_, value)| value | (OPAQUE << 24))
        .ok_or_else(|| format!("invalid color name '{text}'"))
}

/// A colour as `col2rgb` and the plotting functions accept it: a specification, or a palette
/// index written in digits, where 0 is the background.
fn parse_colour(text: &str) -> Result<Colour, String> {
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        let index: usize = text
            .parse()
            .map_err(|_| format!("invalid color specification \"{text}\""))?;
        return Ok(palette_colour(index));
    }
    parse_colour_spec(text)
}

fn palette_colour(index: usize) -> Colour {
    if index == 0 {
        return TRANSPARENT_WHITE;
    }
    PALETTE.with(|palette| {
        let palette = palette.borrow();
        palette
            .get((index - 1) % palette.len().max(1))
            .copied()
            .unwrap_or(TRANSPARENT_WHITE)
    })
}

/// `rgb(red, green, blue, alpha, maxColorValue, names)`.
unsafe fn do_rgb(call: &NativeCall<'_>) -> R<Sexp> {
    let max_value = values::as_real_scalar(call.arg(4));
    let alpha = call.arg(3);
    let has_alpha = alpha != nil();
    let components = if has_alpha { 4 } else { 3 };
    let integer = max_value == 255.0;
    let mut vectors = Vec::with_capacity(components);
    for index in 0..components {
        let kind = if integer {
            SexpType::Integer
        } else {
            SexpType::Real
        };
        vectors.push(coerce_vector(call.arg(index), kind)?);
    }
    let lengths: Vec<usize> = vectors.iter().map(|vector| length(*vector)).collect();
    let count = if lengths.contains(&0) {
        0
    } else {
        lengths.iter().copied().max().unwrap_or(0)
    };
    let mut colours = Vec::with_capacity(count);
    for index in 0..count {
        let mut bytes = [0u32, 0, 0, OPAQUE];
        for (component, vector) in vectors.iter().enumerate() {
            let what = if component == 3 {
                "alpha level"
            } else {
                "color intensity"
            };
            let position = index % lengths[component];
            bytes[component] = if integer {
                let value = values::ints(*vector)[position];
                if !(0..=255).contains(&value) {
                    let shown = if value == NA_INTEGER {
                        "NA".to_owned()
                    } else {
                        value.to_string()
                    };
                    return Err(error(format!("{what} {shown}, not in 0:255")));
                }
                value as u32
            } else {
                let mut value = values::reals(*vector)[position];
                if max_value != 1.0 {
                    value /= max_value;
                }
                if !(0.0..=1.0).contains(&value) {
                    return Err(error(format!("{what} {}, not in [0,1]", general(value))));
                }
                scale_unit(value)
            };
        }
        colours.push(hex(rgba(bytes[0], bytes[1], bytes[2], bytes[3]), has_alpha));
    }
    let result = string_vector(&colours)?;
    let names = call.arg(5);
    if names != nil() {
        let names = coerce_vector(names, SexpType::String)?;
        if length(names) != count {
            return Err(error("invalid 'names' vector"));
        }
        values::set_attr(result, symbols().names, names)?;
    }
    Ok(result)
}

/// C's `%g` of a value in an error message, with R's spelling of the special values.
fn general(value: f64) -> String {
    if values::is_na(value) {
        "NA".to_owned()
    } else if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_infinite() {
        if value > 0.0 {
            "Inf".to_owned()
        } else {
            "-Inf".to_owned()
        }
    } else {
        c_general(value, 6, false)
    }
}

/// The real vectors of `arguments`, recycled to the longest, or `None` when one is empty.
unsafe fn real_arguments(call: &NativeCall<'_>, arguments: &[usize]) -> R<(Vec<Sexp>, usize)> {
    let mut vectors = Vec::with_capacity(arguments.len());
    for &index in arguments {
        vectors.push(coerce_vector(call.arg(index), SexpType::Real)?);
    }
    let lengths: Vec<usize> = vectors.iter().map(|vector| length(*vector)).collect();
    let count = if lengths.contains(&0) {
        0
    } else {
        lengths.iter().copied().max().unwrap_or(0)
    };
    Ok((vectors, count))
}

unsafe fn recycled(vector: Sexp, index: usize) -> f64 {
    let values = values::reals(vector);
    values[index % values.len()]
}

/// `hsv(h, s, v, alpha)`.
unsafe fn do_hsv(call: &NativeCall<'_>) -> R<Sexp> {
    let has_alpha = call.arg(3) != nil();
    let arguments: &[usize] = if has_alpha { &[0, 1, 2, 3] } else { &[0, 1, 2] };
    let (vectors, count) = real_arguments(call, arguments)?;
    let mut colours = Vec::with_capacity(count);
    for index in 0..count {
        let components: Vec<f64> = vectors
            .iter()
            .map(|vector| recycled(*vector, index))
            .collect();
        if components.iter().any(|value| !(0.0..=1.0).contains(value)) {
            return Err(error("invalid hsv color"));
        }
        let [red, green, blue] = hsv_to_rgb(components[0], components[1], components[2]);
        let alpha = if has_alpha {
            scale_unit(components[3])
        } else {
            OPAQUE
        };
        let colour = rgba(scale_unit(red), scale_unit(green), scale_unit(blue), alpha);
        colours.push(hex(colour, has_alpha));
    }
    string_vector(&colours)
}

fn hsv_to_rgb(hue: f64, saturation: f64, value: f64) -> [f64; 3] {
    if saturation == 0.0 {
        return [value; 3];
    }
    let sector = 6.0 * (hue % 1.0);
    let whole = sector.floor();
    let fraction = sector - whole;
    let low = value * (1.0 - saturation);
    let falling = value * (1.0 - saturation * fraction);
    let rising = value * (1.0 - saturation * (1.0 - fraction));
    match whole as i32 {
        0 => [value, rising, low],
        1 => [falling, value, low],
        2 => [low, value, rising],
        3 => [low, falling, value],
        4 => [rising, low, value],
        _ => [value, low, falling],
    }
}

/// `hcl(h, c, l, alpha, fixup)`: polar CIE-LUV under the D65 white point, converted to sRGB.
unsafe fn do_hcl(call: &NativeCall<'_>) -> R<Sexp> {
    let has_alpha = call.arg(3) != nil();
    let fixup = values::as_logical_scalar(call.arg(4)) == 1;
    let arguments: &[usize] = if has_alpha { &[0, 1, 2, 3] } else { &[0, 1, 2] };
    let (vectors, count) = real_arguments(call, arguments)?;
    let mut colours = Vec::with_capacity(count);
    for index in 0..count {
        let components: Vec<f64> = vectors
            .iter()
            .map(|vector| recycled(*vector, index))
            .collect();
        let (hue, chroma, luminance) = (components[0], components[1], components[2]);
        if !hue.is_finite() || !chroma.is_finite() || !luminance.is_finite() {
            colours.push(None);
            continue;
        }
        if !(0.0..=100.0).contains(&luminance) || chroma < 0.0 {
            return Err(error("invalid hcl color"));
        }
        let mut rgb = hcl_to_rgb(hue, chroma, luminance);
        if fixup {
            for channel in &mut rgb {
                *channel = channel.clamp(0.0, 1.0);
            }
        } else if rgb.iter().any(|channel| !(0.0..=1.0).contains(channel)) {
            colours.push(None);
            continue;
        }
        let alpha = if has_alpha {
            let alpha = components[3];
            if !(0.0..=1.0).contains(&alpha) {
                return Err(error(format!(
                    "alpha level {}, not in [0,1]",
                    general(alpha)
                )));
            }
            scale_unit(alpha)
        } else {
            OPAQUE
        };
        let colour = rgba(
            scale_unit(rgb[0]),
            scale_unit(rgb[1]),
            scale_unit(rgb[2]),
            alpha,
        );
        colours.push(Some(hex(colour, has_alpha)));
    }
    values::string_vector_na(&colours)
}

const WHITE_X: f64 = 95.047;
const WHITE_Y: f64 = 100.000;
const WHITE_Z: f64 = 108.883;

fn hcl_to_rgb(hue: f64, chroma: f64, luminance: f64) -> [f64; 3] {
    if luminance <= 0.0 && chroma == 0.0 {
        return [0.0; 3];
    }
    let radians = hue.to_radians();
    let u = chroma * radians.cos();
    let v = chroma * radians.sin();
    let denominator = WHITE_X + 15.0 * WHITE_Y + 3.0 * WHITE_Z;
    let white_u = 4.0 * WHITE_X / denominator;
    let white_v = 9.0 * WHITE_Y / denominator;
    // CIE's lightness inverse: cubic above the knee at L = 8, linear below it.
    let y = WHITE_Y
        * if luminance > 7.999592 {
            ((luminance + 16.0) / 116.0).powi(3)
        } else {
            luminance / 903.3
        };
    let u_prime = u / (13.0 * luminance) + white_u;
    let v_prime = v / (13.0 * luminance) + white_v;
    let x = 9.0 * y * u_prime / (4.0 * v_prime);
    let z = -x / 3.0 - 5.0 * y + 3.0 * y / v_prime;
    let gamma = |linear: f64| {
        if linear > 0.00304 {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        } else {
            12.92 * linear
        }
    };
    [
        gamma((3.240479 * x - 1.537150 * y - 0.498535 * z) / WHITE_Y),
        gamma((-0.969256 * x + 1.875992 * y + 0.041556 * z) / WHITE_Y),
        gamma((0.055648 * x - 0.204043 * y + 1.057311 * z) / WHITE_Y),
    ]
}

/// `gray(level, alpha)`.
unsafe fn do_gray(call: &NativeCall<'_>) -> R<Sexp> {
    let levels = coerce_vector(call.arg(0), SexpType::Real)?;
    let alpha = call.arg(1);
    let alpha = if alpha == nil() {
        None
    } else {
        Some(coerce_vector(alpha, SexpType::Real)?)
    };
    let count = length(levels);
    let mut colours = Vec::with_capacity(count);
    for index in 0..count {
        let level = values::reals(levels)[index];
        if !(0.0..=1.0).contains(&level) {
            return Err(error("invalid gray level, must be in [0,1]."));
        }
        let grey = scale_unit(level);
        let colour = match alpha {
            Some(alpha) if length(alpha) > 0 => {
                let alpha = recycled(alpha, index);
                if !(0.0..=1.0).contains(&alpha) {
                    return Err(error(format!(
                        "alpha level {}, not in [0,1]",
                        general(alpha)
                    )));
                }
                hex(rgba(grey, grey, grey, scale_unit(alpha)), true)
            }
            _ => hex(rgba(grey, grey, grey, OPAQUE), false),
        };
        colours.push(colour);
    }
    string_vector(&colours)
}

/// `col2rgb(col, alpha)`: an integer matrix with a column per colour.
unsafe fn do_col2rgb(call: &NativeCall<'_>) -> R<Sexp> {
    // As in GNU R, anything but numbers and strings (a list, a logical) is read as strings.
    let colours = match call.arg(0).kind() {
        SexpType::String | SexpType::Integer | SexpType::Real => call.arg(0),
        _ => coerce_vector(call.arg(0), SexpType::String)?,
    };
    let with_alpha = values::as_logical_scalar(call.arg(1)) == 1;
    let rows = if with_alpha { 4 } else { 3 };
    let count = length(colours);
    let mut parsed = Vec::with_capacity(count);
    for index in 0..count {
        parsed.push(colour_element(colours, index)?);
    }
    let result = alloc(SexpType::Integer, rows * count)?;
    let cells = values::ints_mut(result);
    for (column, colour) in parsed.iter().enumerate() {
        for (row, channel) in channels(*colour).iter().take(rows).enumerate() {
            cells[column * rows + row] = *channel as i32;
        }
    }
    let dim = values::integer_vector(&[rows as i32, count as i32])?;
    values::set_attr(result, symbols().dim, dim)?;
    let row_names = string_vector(&["red", "green", "blue", "alpha"][..rows])?;
    let column_names = values::names(colours);
    let dimnames = values::list_vector(&[row_names, column_names])?;
    values::set_attr(result, symbols().dimnames, dimnames)?;
    Ok(result)
}

/// Element `index` of a colour vector: strings as specifications or palette indices, numbers
/// as palette indices.
unsafe fn colour_element(colours: Sexp, index: usize) -> R<Colour> {
    match colours.kind() {
        SexpType::String => match values::string_at(colours, index) {
            None => Ok(TRANSPARENT_WHITE),
            Some(text) => parse_colour(&text).map_err(error),
        },
        SexpType::Integer | SexpType::Logical | SexpType::Real => {
            let value = interp::arith::real_at(colours, index);
            if value.is_nan() {
                return Ok(TRANSPARENT_WHITE);
            }
            if value < 0.0 {
                return Err(error(format!(
                    "numerical color values must be >= 0, found {}",
                    value as i64
                )));
            }
            Ok(palette_colour(value as usize))
        }
        _ => Err(error("invalid color specification")),
    }
}

/// `RGB2hsv(rgb)`: a 3-row matrix of intensities in `[0, 1]` to hue, saturation and value.
unsafe fn do_rgb2hsv(call: &NativeCall<'_>) -> R<Sexp> {
    let matrix = coerce_vector(call.arg(0), SexpType::Real)?;
    let count = length(matrix) / 3;
    let result = alloc(SexpType::Real, 3 * count)?;
    let input = values::reals(matrix);
    let output = values::reals_mut(result);
    for column in 0..count {
        let [red, green, blue] = [
            input[3 * column],
            input[3 * column + 1],
            input[3 * column + 2],
        ];
        let max = red.max(green).max(blue);
        let min = red.min(green).min(blue);
        let delta = max - min;
        let (mut hue, saturation) = if max == 0.0 || delta == 0.0 {
            (0.0, if max == 0.0 { 0.0 } else { delta / max })
        } else {
            let sector = if red == max {
                (green - blue) / delta
            } else if green == max {
                2.0 + (blue - red) / delta
            } else {
                4.0 + (red - green) / delta
            };
            (sector / 6.0, delta / max)
        };
        if hue < 0.0 {
            hue += 1.0;
        }
        output[3 * column..3 * column + 3].copy_from_slice(&[hue, saturation, max]);
    }
    let dim = values::integer_vector(&[3, count as i32])?;
    values::set_attr(result, symbols().dim, dim)?;
    let input_dimnames = values::get_attr(call.arg(0), symbols().dimnames);
    let column_names = if input_dimnames.kind() == SexpType::List && length(input_dimnames) == 2 {
        input_dimnames.element(1)
    } else {
        nil()
    };
    let row_names = string_vector(&["h", "s", "v"])?;
    let dimnames = values::list_vector(&[row_names, column_names])?;
    values::set_attr(result, symbols().dimnames, dimnames)?;
    Ok(result)
}

unsafe fn do_colors(_: &NativeCall<'_>) -> R<Sexp> {
    let names: Vec<&str> = COLOUR_NAMES.iter().map(|(name, _)| *name).collect();
    string_vector(&names)
}

/// `palette(value)`: the current palette by name, after replacing it with `value` unless that
/// is empty.
unsafe fn do_palette(call: &NativeCall<'_>) -> R<Sexp> {
    let value = call.arg(0);
    if value.kind() != SexpType::String {
        return Err(error("invalid argument type"));
    }
    let current: Vec<String> = PALETTE.with(|palette| {
        palette
            .borrow()
            .iter()
            .map(|colour| colour_name(*colour))
            .collect()
    });
    let old = string_vector(&current)?;
    let count = length(value);
    if count == 1 {
        if values::string_at(value, 0).as_deref() != Some("default") {
            return Err(error("unknown palette (need >= 2 colors)"));
        }
        PALETTE.with(|palette| *palette.borrow_mut() = default_palette());
    } else if count > 1 {
        if count > MAX_PALETTE {
            return Err(error(format!("maximum number of colors is {MAX_PALETTE}")));
        }
        let mut colours = Vec::with_capacity(count);
        for index in 0..count {
            let text = values::string_at(value, index)
                .map_or_else(|| "NA".to_owned(), |text| text.into_owned());
            colours.push(parse_colour_spec(&text).map_err(error)?);
        }
        PALETTE.with(|palette| *palette.borrow_mut() = colours);
    }
    Ok(old)
}

/// `palette2(value)`: the palette as packed integers, after replacing it with `value` unless
/// that is `NULL`; the display list saves and restores palettes this way.
unsafe fn do_palette2(call: &NativeCall<'_>) -> R<Sexp> {
    let current: Vec<i32> = PALETTE.with(|palette| {
        palette
            .borrow()
            .iter()
            .map(|colour| *colour as i32)
            .collect()
    });
    let old = values::integer_vector(&current)?;
    let value = call.arg(0);
    if value != nil() {
        if value.kind() != SexpType::Integer {
            return Err(error("requires INTSXP argument"));
        }
        if length(value) > MAX_PALETTE {
            return Err(error(format!("maximum number of colors is {MAX_PALETTE}")));
        }
        let colours: Vec<Colour> = values::ints(value)
            .iter()
            .map(|colour| *colour as u32)
            .collect();
        PALETTE.with(|palette| *palette.borrow_mut() = colours);
    }
    Ok(old)
}

unsafe fn do_cairo_props(call: &NativeCall<'_>) -> R<Sexp> {
    match values::as_integer_scalar(call.arg(0)) {
        // Cairo with FreeType and with Pango, so `bitmapType` is "cairo" as in a desktop build.
        1 | 2 => scalar_bool(true),
        _ => Ok(nil()),
    }
}

unsafe fn do_bitmap_versions(_: &NativeCall<'_>) -> R<Sexp> {
    let result = string_vector(&["", "", ""])?;
    let names = string_vector(&["libpng", "jpeg", "libtiff"])?;
    values::set_attr(result, symbols().names, names)?;
    Ok(result)
}

/// `chull(x)`: the indices of the points of an n-by-2 matrix on its convex hull, without points
/// that lie on an edge between two others and keeping the first of duplicated points.
unsafe fn do_chull(call: &NativeCall<'_>) -> R<Sexp> {
    let matrix = coerce_vector(call.arg(0), SexpType::Real)?;
    let count = length(matrix) / 2;
    let coordinates = values::reals(matrix);
    let point = |index: usize| (coordinates[index], coordinates[count + index]);
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by(|&left, &right| {
        let (left_point, right_point) = (point(left), point(right));
        left_point
            .0
            .total_cmp(&right_point.0)
            .then(left_point.1.total_cmp(&right_point.1))
            .then(left.cmp(&right))
    });
    order.dedup_by(|later, earlier| point(*later) == point(*earlier));
    if order.len() < 3 {
        let indices: Vec<i32> = order.iter().map(|index| *index as i32 + 1).collect();
        return values::integer_vector(&indices);
    }
    let cross = |origin: usize, first: usize, second: usize| {
        let (origin, first, second) = (point(origin), point(first), point(second));
        (first.0 - origin.0) * (second.1 - origin.1) - (first.1 - origin.1) * (second.0 - origin.0)
    };
    let mut hull: Vec<usize> = Vec::with_capacity(2 * order.len());
    for pass in 0..2 {
        let start = hull.len();
        let sequence: Box<dyn Iterator<Item = &usize>> = if pass == 0 {
            Box::new(order.iter())
        } else {
            Box::new(order.iter().rev())
        };
        for &index in sequence {
            while hull.len() >= start + 2
                && cross(hull[hull.len() - 2], hull[hull.len() - 1], index) <= 0.0
            {
                hull.pop();
            }
            hull.push(index);
        }
        hull.pop();
    }
    let indices: Vec<i32> = hull.iter().map(|index| *index as i32 + 1).collect();
    values::integer_vector(&indices)
}

/// `R_GAxisPars(usr, log, nintLog)`: `list(axp = c(first, last), n = intervals)` for the ticks
/// an axis spanning `usr` gets. On a log axis `usr` is in decades and `n` is the tick code of
/// `par("xaxp")`.
unsafe fn do_axis_pars(call: &NativeCall<'_>) -> R<Sexp> {
    let usr = coerce_vector(call.arg(0), SexpType::Real)?;
    if length(usr) != 2 {
        return Err(error("'usr' must be numeric of length 2"));
    }
    let log = values::as_logical_scalar(call.arg(1)) == 1;
    let intervals = values::as_integer_scalar(call.arg(2));
    let usr = [values::reals(usr)[0], values::reals(usr)[1]];
    let mut warnings = Vec::new();
    let axp = axis_parameters(usr, intervals, log, 0, &mut warnings);
    for warning in warnings {
        call.warning(warning)?;
    }
    let [first, last, count] = axp?;
    let axp = values::real_vector(&[first, last])?;
    values::named_list(&[("axp", axp), ("n", scalar_integer(count as i32)?)])
}

/// `R_CreateAtVector(axp, usr, nint, log)`: the tick positions for `par("xaxp")`-style `axp`
/// on an axis spanning `usr` (not logged).
unsafe fn do_create_at_vector(call: &NativeCall<'_>) -> R<Sexp> {
    let axp = coerce_vector(call.arg(0), SexpType::Real)?;
    let usr = coerce_vector(call.arg(1), SexpType::Real)?;
    if length(axp) != 3 {
        return Err(error("'axp' must be numeric of length 3"));
    }
    if length(usr) != 2 {
        return Err(error("'usr' must be numeric of length 2"));
    }
    let intervals = values::as_integer_scalar(call.arg(2));
    let log = values::as_logical_scalar(call.arg(3)) == 1;
    let axp = values::reals(axp);
    let usr = values::reals(usr);
    let ticks = at_vector([axp[0], axp[1], axp[2]], [usr[0], usr[1]], intervals, log);
    values::real_vector(&ticks)
}

pub fn at_vector(axp: [f64; 3], usr: [f64; 2], intervals: i32, log: bool) -> Vec<f64> {
    let [first, last, code] = axp;
    if !log || code < 0.0 {
        // `count` intervals, so a count of zero is the one tick at `first`. A tick within a
        // hundredth of a step of zero is zero.
        let count = (code.abs() + 0.25) as usize;
        let divisions = count.max(1) as f64;
        let range = last - first;
        let zeroed = |tick: f64, small: f64| if tick.abs() < small { 0.0 } else { tick };
        if range.is_finite() {
            let small = range.abs() / 100.0 / divisions;
            return (0..=count)
                .map(|index| zeroed(first + (index as f64 / divisions) * range, small))
                .collect();
        }
        // The span overflows, so the step divides each end first, and each half of the ticks
        // is counted from its own end so that none passes through infinity.
        let step = last / divisions - first / divisions;
        let small = step.abs() / 100.0;
        let half = count / 2;
        let mut ticks = vec![0.0; count + 1];
        for (index, tick) in ticks.iter_mut().enumerate() {
            *tick = if index <= half {
                zeroed(first + index as f64 * step, small)
            } else {
                zeroed(last - (count - index) as f64 * step, small)
            };
        }
        return ticks;
    }
    let count = (code + 0.5) as i32;
    if !(first > 0.0 && last.is_finite() && last >= first) {
        return Vec::new();
    }
    let (low, high) = (usr[0].min(usr[1]), usr[0].max(usr[1]));
    let inside = |tick: f64| tick >= low * (1.0 - 1e-7) && tick <= high * (1.0 + 1e-7);
    let multiples: &[f64] = match count {
        2 => &[1.0, 5.0],
        3 => &[1.0, 2.0, 5.0],
        _ => &[1.0],
    };
    let mut ticks = Vec::new();
    if count == 1 {
        // The ratio of the ends can overflow, so decades are counted on the log scale.
        let first_decade = first.log10();
        let decades = (last.log10() - first_decade).round().clamp(0.0, 700.0) as i32;
        let intervals = intervals.max(1);
        // Too many decades for the wanted number of intervals: every few decades only. GNU R
        // also skips the first decades when the count is well past a multiple of the
        // intervals, which only happens for more than five intervals.
        let stride = (decades / intervals).max(1);
        let excess = decades % intervals;
        let mut exponent = if decades >= intervals && excess >= 5 {
            (excess - 2) / 2 + 1
        } else {
            0
        };
        while exponent <= decades {
            let tick = 10f64.powf(first_decade + f64::from(exponent));
            if inside(tick) {
                ticks.push(tick);
            }
            exponent += stride;
        }
        return ticks;
    }
    let mut decade = 10f64
        .powf(first.log10().floor() - 1.0)
        .max(f64::MIN_POSITIVE);
    while decade.is_finite() && decade <= high * 10.0 {
        for multiple in multiples {
            let tick = decade * multiple;
            if inside(tick) {
                ticks.push(tick);
            }
        }
        decade *= 10.0;
    }
    ticks
}

/// `contourLines(x, y, z, levels)`: the contour lines of `z` over the grid `x` by `y`, as a
/// list with `level`, `x` and `y` per line.
unsafe fn do_contour_lines(call: &NativeCall<'_>) -> R<Sexp> {
    let x = coerce_vector(call.arg(0), SexpType::Real)?;
    let y = coerce_vector(call.arg(1), SexpType::Real)?;
    let z = coerce_vector(call.arg(2), SexpType::Real)?;
    let levels = coerce_vector(call.arg(3), SexpType::Real)?;
    let (x, y, z) = (
        values::reals(x).to_vec(),
        values::reals(y).to_vec(),
        values::reals(z).to_vec(),
    );
    contour_lines(&x, &y, &z, values::reals(levels))
}

/// The contour lines of `z` over the grid `x` by `y` at each of `levels`, as a list with
/// `level`, `x` and `y` per line.
pub unsafe fn contour_lines(x: &[f64], y: &[f64], z: &[f64], levels: &[f64]) -> R<Sexp> {
    if x.len() < 2 || y.len() < 2 {
        return Err(error("insufficient 'x' or 'y' values"));
    }
    if z.len() != x.len() * y.len() {
        return Err(error("dimension mismatch"));
    }
    let grid = Grid { x, y, z };
    let mut lines = Vec::new();
    for &level in levels {
        for line in contour_level(&grid, level) {
            let (xs, ys): (Vec<f64>, Vec<f64>) = line.into_iter().unzip();
            let entry = values::named_list(&[
                ("level", values::scalar_real(level)?),
                ("x", values::real_vector(&xs)?),
                ("y", values::real_vector(&ys)?),
            ])?;
            lines.push(entry);
        }
    }
    values::list_vector(&lines)
}

struct Grid<'a> {
    x: &'a [f64],
    y: &'a [f64],
    z: &'a [f64],
}

impl Grid<'_> {
    fn value(&self, column: usize, row: usize) -> f64 {
        self.z[column + row * self.x.len()]
    }
}

/// How an edge runs from its grid point: along x, along y, or across its cell from the
/// lower-left corner (`Rising`) or from the lower-right corner (`Falling`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EdgeKind {
    AlongX,
    AlongY,
    Rising,
    Falling,
}

/// A grid edge: the grid point it is anchored at (the lower-left corner of its cell for a
/// diagonal) and how it runs.
type Edge = (usize, usize, EdgeKind);

/// The lines of one level, in the order and direction GNU R gives them.
///
/// A grid value equal to the level counts as a thousandth of the value range above it. Each grid
/// cell the level passes through holds one segment, from the first of its crossed edges to the
/// second, taking them as bottom, left, right, top. A saddle holds two: top to right and left to
/// bottom, or bottom to right and left to top when the saddle point of the bilinear surface through
/// the corners lies strictly on the lower-left corner's side of the level. A cell with one missing
/// corner is the triangle of the other three, whose edges count as vertical, horizontal, diagonal;
/// a cell with more is skipped. A line starts at the first unused segment, by x and then by y, and
/// follows neighbouring segments forwards and then backwards until it reaches the boundary or
/// closes, in which case its first point is repeated at the end.
fn contour_level(grid: &Grid<'_>, level: f64) -> Vec<Vec<(f64, f64)>> {
    let columns = grid.x.len();
    let rows = grid.y.len();
    let cells_x = columns - 1;
    let cells_y = rows - 1;
    let (low, high) = grid
        .z
        .iter()
        .filter(|value| value.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| {
            (low.min(*value), high.max(*value))
        });
    let nudge = 1e-3 * (high - low);
    let value = |column: usize, row: usize| {
        let value = grid.value(column, row);
        if value == level { value + nudge } else { value }
    };
    let ends = |edge: Edge| -> [(usize, usize); 2] {
        let (column, row, kind) = edge;
        match kind {
            EdgeKind::AlongX => [(column, row), (column + 1, row)],
            EdgeKind::AlongY => [(column, row), (column, row + 1)],
            EdgeKind::Rising => [(column, row), (column + 1, row + 1)],
            EdgeKind::Falling => [(column + 1, row), (column, row + 1)],
        }
    };
    let crossing = |edge: Edge| -> Option<(f64, f64)> {
        let [(column, row), (column2, row2)] = ends(edge);
        let (first, second) = (value(column, row), value(column2, row2));
        if !first.is_finite() || !second.is_finite() || (first >= level) == (second >= level) {
            return None;
        }
        let fraction = (level - first) / (second - first);
        Some((
            grid.x[column] + fraction * (grid.x[column2] - grid.x[column]),
            grid.y[row] + fraction * (grid.y[row2] - grid.y[row]),
        ))
    };
    let mut segments: Vec<Vec<[Edge; 2]>> = vec![Vec::new(); cells_x * cells_y];
    for column in 0..cells_x {
        for row in 0..cells_y {
            let corners = [
                value(column, row),
                value(column + 1, row),
                value(column, row + 1),
                value(column + 1, row + 1),
            ];
            let bottom = (column, row, EdgeKind::AlongX);
            let left = (column, row, EdgeKind::AlongY);
            let right = (column + 1, row, EdgeKind::AlongY);
            let top = (column, row + 1, EdgeKind::AlongX);
            let rising = (column, row, EdgeKind::Rising);
            let falling = (column, row, EdgeKind::Falling);
            let missing: Vec<usize> = (0..4)
                .filter(|corner| !corners[*corner].is_finite())
                .collect();
            let candidates: Vec<Edge> = match missing.as_slice() {
                [] => vec![bottom, left, right, top],
                [0] => vec![right, top, falling],
                [1] => vec![left, top, rising],
                [2] => vec![right, bottom, rising],
                [3] => vec![left, bottom, falling],
                _ => continue,
            };
            let crossed: Vec<Edge> = candidates
                .into_iter()
                .filter(|edge| crossing(*edge).is_some())
                .collect();
            let cell = &mut segments[column * cells_y + row];
            match crossed.len() {
                2 => cell.push([crossed[0], crossed[1]]),
                4 => {
                    // The value at the saddle point of the bilinear surface through the corners,
                    // relative to the level.
                    let [lower_left, lower_right, upper_left, upper_right] =
                        corners.map(|corner| corner - level);
                    let saddle = (lower_left * upper_right - lower_right * upper_left)
                        / (lower_left + upper_right - lower_right - upper_left);
                    let saddle_with_lower_left = if lower_left > 0.0 {
                        saddle > 0.0
                    } else {
                        saddle < 0.0
                    };
                    if saddle_with_lower_left {
                        cell.push([bottom, right]);
                        cell.push([left, top]);
                    } else {
                        cell.push([top, right]);
                        cell.push([left, bottom]);
                    }
                }
                _ => {}
            }
        }
    }
    let cells_of = |edge: Edge| -> [Option<(usize, usize)>; 2] {
        let (column, row, kind) = edge;
        match kind {
            EdgeKind::AlongX => [
                (row > 0 && column < cells_x).then(|| (column, row - 1)),
                (row < cells_y && column < cells_x).then_some((column, row)),
            ],
            EdgeKind::AlongY => [
                (column > 0 && row < cells_y).then(|| (column - 1, row)),
                (column < cells_x && row < cells_y).then_some((column, row)),
            ],
            EdgeKind::Rising | EdgeKind::Falling => [Some((column, row)), None],
        }
    };
    // Takes the unused segment containing `edge` in the cell on the other side of it from
    // `cell`, returning that cell and the segment's other edge.
    let take_next = |segments: &mut Vec<Vec<[Edge; 2]>>,
                     cell: (usize, usize),
                     edge: Edge|
     -> Option<((usize, usize), Edge)> {
        let next_cell = cells_of(edge)
            .into_iter()
            .flatten()
            .find(|other| *other != cell)?;
        let list = &mut segments[next_cell.0 * cells_y + next_cell.1];
        let position = list.iter().position(|segment| segment.contains(&edge))?;
        let segment = list.remove(position);
        let other = if segment[0] == edge {
            segment[1]
        } else {
            segment[0]
        };
        Some((next_cell, other))
    };
    let mut lines = Vec::new();
    for column in 0..cells_x {
        for row in 0..cells_y {
            let cell = (column, row);
            while !segments[column * cells_y + row].is_empty() {
                let [start, end] = segments[column * cells_y + row].remove(0);
                let mut forward = vec![start, end];
                let mut current = (cell, end);
                let mut closed = false;
                while let Some((next_cell, next_edge)) =
                    take_next(&mut segments, current.0, current.1)
                {
                    forward.push(next_edge);
                    if next_edge == start {
                        closed = true;
                        break;
                    }
                    current = (next_cell, next_edge);
                }
                let mut edges = Vec::new();
                if !closed {
                    let mut current = (cell, start);
                    while let Some((next_cell, next_edge)) =
                        take_next(&mut segments, current.0, current.1)
                    {
                        edges.push(next_edge);
                        current = (next_cell, next_edge);
                    }
                    edges.reverse();
                }
                edges.extend(forward);
                lines.push(edges.into_iter().filter_map(crossing).collect());
            }
        }
    }
    lines
}

/// `C_BinCount(x, breaks, right, include.border)`: how many values fall in each interval of
/// `breaks`. A value on an inner break counts in the interval below it when `right` and in the
/// one above otherwise; a value on the first break always counts, and one on the last break
/// only with `include.border`. `hist` widens the breaks by a fuzz first, which is how its
/// `include.lowest` reaches the open end.
unsafe fn do_bin_count(call: &NativeCall<'_>) -> R<Sexp> {
    let x = coerce_vector(call.arg(0), SexpType::Real)?;
    let breaks = coerce_vector(call.arg(1), SexpType::Real)?;
    let right = values::as_logical_scalar(call.arg(2)) == 1;
    let include_border = values::as_logical_scalar(call.arg(3)) == 1;
    let breaks = values::reals(breaks);
    let bins = breaks.len().saturating_sub(1);
    let mut counts = vec![0i32; bins];
    for &value in values::reals(x) {
        if !value.is_finite() || bins == 0 || value < breaks[0] || value > breaks[bins] {
            continue;
        }
        if value == breaks[bins] && !include_border {
            continue;
        }
        // The number of inner breaks below the value, or at it unless intervals close on the
        // right.
        let inner = &breaks[1..bins];
        let bin = if right {
            inner.partition_point(|brk| *brk < value)
        } else {
            inner.partition_point(|brk| *brk <= value)
        };
        counts[bin] += 1;
    }
    values::integer_vector(&counts)
}

/// `stem(x, scale, width, atom)`'s display, a port of GNU R's `stem_leaf` (graphics' `stem.c`),
/// whose arithmetic, integer truncations included, decides every stem and leaf. `stem()` has
/// already dropped the values that are not finite.
unsafe fn do_stem_leaf(call: &NativeCall<'_>) -> R<Sexp> {
    let x = call.arg(0);
    let scale = call.arg(1);
    if x.kind() != SexpType::Real || scale.kind() != SexpType::Real {
        return Err(error("invalid input"));
    }
    let width = values::as_integer_scalar(call.arg(2));
    if width == NA_INTEGER {
        return Err(error("invalid 'width' argument"));
    }
    let scale = values::as_real_scalar(scale);
    if !scale.is_finite() {
        return Err(error("invalid 'scale' argument"));
    }
    let atom = values::as_real_scalar(call.arg(3));
    if !atom.is_finite() {
        return Err(error("invalid 'atom' argument"));
    }
    let mut x = values::reals(x).to_vec();
    x.sort_by(f64::total_cmp);
    // R 4.5.0 prints a single value, which earlier releases left without output.
    let single_prints = interp::system::r_at_least(4, 5);
    if x.is_empty() || (x.len() == 1 && !single_prints) {
        return Ok(nil());
    }
    let text = stem_leaf(&x, scale, width, atom, single_prints);
    interp::write_console(text.as_bytes(), false);
    Ok(nil())
}

/// The display of the sorted, finite, non-empty `x`. `rounded_width` takes the stem width from
/// the rounded extremes, as R 4.5.0 and later do.
fn stem_leaf(x: &[f64], scale: f64, width: i32, atom: f64, rounded_width: bool) -> String {
    let n = x.len();
    let first = x[0];
    let last = x[n - 1];
    let mut text = String::from("\n");
    let mut mu = 10.0;
    let mut c;
    if last > first {
        let r = atom + (last - first) / scale;
        c = r_pow_di(10.0, (1.0 - r.log10().floor()) as i32);
        let mm = ((r * c / 25.0) as i32).clamp(0, 2);
        let k = 3 * mm + 2 - 150 / (n as i32 + 50);
        if (k - 1) * (k - 2) * (k - 5) == 0 {
            c *= 10.0;
        }
        let largest = first.abs().max(last.abs());
        while largest * c > f64::from(i32::MAX) {
            c /= 10.0;
        }
        if k * (k - 4) * (k - 8) == 0 {
            mu = 5.0;
        }
        if (k - 1) * (k - 5) * (k - 6) == 0 {
            mu = 20.0;
        }
    } else {
        let r = atom + first.abs() / scale;
        c = r_pow_di(10.0, (1.0 - r.log10().floor()) as i32);
    }
    let rounded = |value: f64| {
        if value < 0.0 {
            value * c - 0.5
        } else {
            value * c + 0.5
        }
    };
    let (low_stem, high_stem) = if rounded_width {
        (rounded(first), rounded(last))
    } else {
        (first * c, last * c)
    };
    let low_stem = (low_stem / mu).floor() * mu;
    let high_stem = (high_stem / mu).floor() * mu;
    let low_digits = if low_stem < 0.0 {
        (-low_stem).log10().floor() as i32 + 1
    } else {
        0
    };
    let high_digits = if high_stem > 0.0 {
        high_stem.log10().floor() as i32
    } else {
        0
    };
    let digits = low_digits.max(high_digits) as usize;
    let mut lo = (first * c / mu).floor() * mu;
    if lo < 0.0 && (first * c).floor() == lo {
        lo -= mu;
    }
    let mut hi = lo + mu;
    if (first * c + 0.5).floor() > hi {
        lo = hi;
        hi = lo + mu;
    }
    let point = 1 - (c.log10() + 0.5).floor() as i32;
    text.push_str("  The decimal point is ");
    match point.cmp(&0) {
        std::cmp::Ordering::Equal => text.push_str("at the |\n\n"),
        order => text.push_str(&format!(
            "{} digit(s) to the {} of the |\n\n",
            point.abs(),
            if order.is_gt() { "right" } else { "left" }
        )),
    }
    let mut index = 0;
    loop {
        let (close, distant) = if lo < 0.0 { (hi, lo) } else { (lo, hi) };
        let (close, distant) = (close as i32, distant as i32);
        if close / 10 == 0 && distant < 0 {
            text.push_str(&format!("  {:>digits$} | ", "-0"));
        } else {
            text.push_str(&format!("  {:>digits$} | ", close / 10));
        }
        let mut leaves = 0;
        while index < n {
            let value = x[index];
            let leaf = rounded(value) as i32;
            let leaf_value = f64::from(leaf);
            if (hi == 0.0 && value >= 0.0)
                || (lo < 0.0 && leaf_value > hi)
                || (lo >= 0.0 && leaf_value >= hi)
            {
                break;
            }
            leaves += 1;
            if leaves <= width - 12 {
                text.push(char::from(b'0' + (leaf.unsigned_abs() % 10) as u8));
            }
            index += 1;
        }
        if leaves > width {
            text.push_str(&format!("+{}", leaves - width));
        }
        text.push('\n');
        if index >= n {
            break;
        }
        hi += mu;
        lo += mu;
    }
    text.push('\n');
    text
}

/// GNU R's colour names and their values (red in the low byte), in the order `colors()`
/// lists them.
const COLOUR_NAMES: &[(&str, u32)] = &[
    ("white", 0xFFFFFF),
    ("aliceblue", 0xFFF8F0),
    ("antiquewhite", 0xD7EBFA),
    ("antiquewhite1", 0xDBEFFF),
    ("antiquewhite2", 0xCCDFEE),
    ("antiquewhite3", 0xB0C0CD),
    ("antiquewhite4", 0x78838B),
    ("aquamarine", 0xD4FF7F),
    ("aquamarine1", 0xD4FF7F),
    ("aquamarine2", 0xC6EE76),
    ("aquamarine3", 0xAACD66),
    ("aquamarine4", 0x748B45),
    ("azure", 0xFFFFF0),
    ("azure1", 0xFFFFF0),
    ("azure2", 0xEEEEE0),
    ("azure3", 0xCDCDC1),
    ("azure4", 0x8B8B83),
    ("beige", 0xDCF5F5),
    ("bisque", 0xC4E4FF),
    ("bisque1", 0xC4E4FF),
    ("bisque2", 0xB7D5EE),
    ("bisque3", 0x9EB7CD),
    ("bisque4", 0x6B7D8B),
    ("black", 0x000000),
    ("blanchedalmond", 0xCDEBFF),
    ("blue", 0xFF0000),
    ("blue1", 0xFF0000),
    ("blue2", 0xEE0000),
    ("blue3", 0xCD0000),
    ("blue4", 0x8B0000),
    ("blueviolet", 0xE22B8A),
    ("brown", 0x2A2AA5),
    ("brown1", 0x4040FF),
    ("brown2", 0x3B3BEE),
    ("brown3", 0x3333CD),
    ("brown4", 0x23238B),
    ("burlywood", 0x87B8DE),
    ("burlywood1", 0x9BD3FF),
    ("burlywood2", 0x91C5EE),
    ("burlywood3", 0x7DAACD),
    ("burlywood4", 0x55738B),
    ("cadetblue", 0xA09E5F),
    ("cadetblue1", 0xFFF598),
    ("cadetblue2", 0xEEE58E),
    ("cadetblue3", 0xCDC57A),
    ("cadetblue4", 0x8B8653),
    ("chartreuse", 0x00FF7F),
    ("chartreuse1", 0x00FF7F),
    ("chartreuse2", 0x00EE76),
    ("chartreuse3", 0x00CD66),
    ("chartreuse4", 0x008B45),
    ("chocolate", 0x1E69D2),
    ("chocolate1", 0x247FFF),
    ("chocolate2", 0x2176EE),
    ("chocolate3", 0x1D66CD),
    ("chocolate4", 0x13458B),
    ("coral", 0x507FFF),
    ("coral1", 0x5672FF),
    ("coral2", 0x506AEE),
    ("coral3", 0x455BCD),
    ("coral4", 0x2F3E8B),
    ("cornflowerblue", 0xED9564),
    ("cornsilk", 0xDCF8FF),
    ("cornsilk1", 0xDCF8FF),
    ("cornsilk2", 0xCDE8EE),
    ("cornsilk3", 0xB1C8CD),
    ("cornsilk4", 0x78888B),
    ("cyan", 0xFFFF00),
    ("cyan1", 0xFFFF00),
    ("cyan2", 0xEEEE00),
    ("cyan3", 0xCDCD00),
    ("cyan4", 0x8B8B00),
    ("darkblue", 0x8B0000),
    ("darkcyan", 0x8B8B00),
    ("darkgoldenrod", 0x0B86B8),
    ("darkgoldenrod1", 0x0FB9FF),
    ("darkgoldenrod2", 0x0EADEE),
    ("darkgoldenrod3", 0x0C95CD),
    ("darkgoldenrod4", 0x08658B),
    ("darkgray", 0xA9A9A9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xA9A9A9),
    ("darkkhaki", 0x6BB7BD),
    ("darkmagenta", 0x8B008B),
    ("darkolivegreen", 0x2F6B55),
    ("darkolivegreen1", 0x70FFCA),
    ("darkolivegreen2", 0x68EEBC),
    ("darkolivegreen3", 0x5ACDA2),
    ("darkolivegreen4", 0x3D8B6E),
    ("darkorange", 0x008CFF),
    ("darkorange1", 0x007FFF),
    ("darkorange2", 0x0076EE),
    ("darkorange3", 0x0066CD),
    ("darkorange4", 0x00458B),
    ("darkorchid", 0xCC3299),
    ("darkorchid1", 0xFF3EBF),
    ("darkorchid2", 0xEE3AB2),
    ("darkorchid3", 0xCD329A),
    ("darkorchid4", 0x8B2268),
    ("darkred", 0x00008B),
    ("darksalmon", 0x7A96E9),
    ("darkseagreen", 0x8FBC8F),
    ("darkseagreen1", 0xC1FFC1),
    ("darkseagreen2", 0xB4EEB4),
    ("darkseagreen3", 0x9BCD9B),
    ("darkseagreen4", 0x698B69),
    ("darkslateblue", 0x8B3D48),
    ("darkslategray", 0x4F4F2F),
    ("darkslategray1", 0xFFFF97),
    ("darkslategray2", 0xEEEE8D),
    ("darkslategray3", 0xCDCD79),
    ("darkslategray4", 0x8B8B52),
    ("darkslategrey", 0x4F4F2F),
    ("darkturquoise", 0xD1CE00),
    ("darkviolet", 0xD30094),
    ("deeppink", 0x9314FF),
    ("deeppink1", 0x9314FF),
    ("deeppink2", 0x8912EE),
    ("deeppink3", 0x7610CD),
    ("deeppink4", 0x500A8B),
    ("deepskyblue", 0xFFBF00),
    ("deepskyblue1", 0xFFBF00),
    ("deepskyblue2", 0xEEB200),
    ("deepskyblue3", 0xCD9A00),
    ("deepskyblue4", 0x8B6800),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0xFF901E),
    ("dodgerblue1", 0xFF901E),
    ("dodgerblue2", 0xEE861C),
    ("dodgerblue3", 0xCD7418),
    ("dodgerblue4", 0x8B4E10),
    ("firebrick", 0x2222B2),
    ("firebrick1", 0x3030FF),
    ("firebrick2", 0x2C2CEE),
    ("firebrick3", 0x2626CD),
    ("firebrick4", 0x1A1A8B),
    ("floralwhite", 0xF0FAFF),
    ("forestgreen", 0x228B22),
    ("gainsboro", 0xDCDCDC),
    ("ghostwhite", 0xFFF8F8),
    ("gold", 0x00D7FF),
    ("gold1", 0x00D7FF),
    ("gold2", 0x00C9EE),
    ("gold3", 0x00ADCD),
    ("gold4", 0x00758B),
    ("goldenrod", 0x20A5DA),
    ("goldenrod1", 0x25C1FF),
    ("goldenrod2", 0x22B4EE),
    ("goldenrod3", 0x1D9BCD),
    ("goldenrod4", 0x14698B),
    ("gray", 0xBEBEBE),
    ("gray0", 0x000000),
    ("gray1", 0x030303),
    ("gray2", 0x050505),
    ("gray3", 0x080808),
    ("gray4", 0x0A0A0A),
    ("gray5", 0x0D0D0D),
    ("gray6", 0x0F0F0F),
    ("gray7", 0x121212),
    ("gray8", 0x141414),
    ("gray9", 0x171717),
    ("gray10", 0x1A1A1A),
    ("gray11", 0x1C1C1C),
    ("gray12", 0x1F1F1F),
    ("gray13", 0x212121),
    ("gray14", 0x242424),
    ("gray15", 0x262626),
    ("gray16", 0x292929),
    ("gray17", 0x2B2B2B),
    ("gray18", 0x2E2E2E),
    ("gray19", 0x303030),
    ("gray20", 0x333333),
    ("gray21", 0x363636),
    ("gray22", 0x383838),
    ("gray23", 0x3B3B3B),
    ("gray24", 0x3D3D3D),
    ("gray25", 0x404040),
    ("gray26", 0x424242),
    ("gray27", 0x454545),
    ("gray28", 0x474747),
    ("gray29", 0x4A4A4A),
    ("gray30", 0x4D4D4D),
    ("gray31", 0x4F4F4F),
    ("gray32", 0x525252),
    ("gray33", 0x545454),
    ("gray34", 0x575757),
    ("gray35", 0x595959),
    ("gray36", 0x5C5C5C),
    ("gray37", 0x5E5E5E),
    ("gray38", 0x616161),
    ("gray39", 0x636363),
    ("gray40", 0x666666),
    ("gray41", 0x696969),
    ("gray42", 0x6B6B6B),
    ("gray43", 0x6E6E6E),
    ("gray44", 0x707070),
    ("gray45", 0x737373),
    ("gray46", 0x757575),
    ("gray47", 0x787878),
    ("gray48", 0x7A7A7A),
    ("gray49", 0x7D7D7D),
    ("gray50", 0x7F7F7F),
    ("gray51", 0x828282),
    ("gray52", 0x858585),
    ("gray53", 0x878787),
    ("gray54", 0x8A8A8A),
    ("gray55", 0x8C8C8C),
    ("gray56", 0x8F8F8F),
    ("gray57", 0x919191),
    ("gray58", 0x949494),
    ("gray59", 0x969696),
    ("gray60", 0x999999),
    ("gray61", 0x9C9C9C),
    ("gray62", 0x9E9E9E),
    ("gray63", 0xA1A1A1),
    ("gray64", 0xA3A3A3),
    ("gray65", 0xA6A6A6),
    ("gray66", 0xA8A8A8),
    ("gray67", 0xABABAB),
    ("gray68", 0xADADAD),
    ("gray69", 0xB0B0B0),
    ("gray70", 0xB3B3B3),
    ("gray71", 0xB5B5B5),
    ("gray72", 0xB8B8B8),
    ("gray73", 0xBABABA),
    ("gray74", 0xBDBDBD),
    ("gray75", 0xBFBFBF),
    ("gray76", 0xC2C2C2),
    ("gray77", 0xC4C4C4),
    ("gray78", 0xC7C7C7),
    ("gray79", 0xC9C9C9),
    ("gray80", 0xCCCCCC),
    ("gray81", 0xCFCFCF),
    ("gray82", 0xD1D1D1),
    ("gray83", 0xD4D4D4),
    ("gray84", 0xD6D6D6),
    ("gray85", 0xD9D9D9),
    ("gray86", 0xDBDBDB),
    ("gray87", 0xDEDEDE),
    ("gray88", 0xE0E0E0),
    ("gray89", 0xE3E3E3),
    ("gray90", 0xE5E5E5),
    ("gray91", 0xE8E8E8),
    ("gray92", 0xEBEBEB),
    ("gray93", 0xEDEDED),
    ("gray94", 0xF0F0F0),
    ("gray95", 0xF2F2F2),
    ("gray96", 0xF5F5F5),
    ("gray97", 0xF7F7F7),
    ("gray98", 0xFAFAFA),
    ("gray99", 0xFCFCFC),
    ("gray100", 0xFFFFFF),
    ("green", 0x00FF00),
    ("green1", 0x00FF00),
    ("green2", 0x00EE00),
    ("green3", 0x00CD00),
    ("green4", 0x008B00),
    ("greenyellow", 0x2FFFAD),
    ("grey", 0xBEBEBE),
    ("grey0", 0x000000),
    ("grey1", 0x030303),
    ("grey2", 0x050505),
    ("grey3", 0x080808),
    ("grey4", 0x0A0A0A),
    ("grey5", 0x0D0D0D),
    ("grey6", 0x0F0F0F),
    ("grey7", 0x121212),
    ("grey8", 0x141414),
    ("grey9", 0x171717),
    ("grey10", 0x1A1A1A),
    ("grey11", 0x1C1C1C),
    ("grey12", 0x1F1F1F),
    ("grey13", 0x212121),
    ("grey14", 0x242424),
    ("grey15", 0x262626),
    ("grey16", 0x292929),
    ("grey17", 0x2B2B2B),
    ("grey18", 0x2E2E2E),
    ("grey19", 0x303030),
    ("grey20", 0x333333),
    ("grey21", 0x363636),
    ("grey22", 0x383838),
    ("grey23", 0x3B3B3B),
    ("grey24", 0x3D3D3D),
    ("grey25", 0x404040),
    ("grey26", 0x424242),
    ("grey27", 0x454545),
    ("grey28", 0x474747),
    ("grey29", 0x4A4A4A),
    ("grey30", 0x4D4D4D),
    ("grey31", 0x4F4F4F),
    ("grey32", 0x525252),
    ("grey33", 0x545454),
    ("grey34", 0x575757),
    ("grey35", 0x595959),
    ("grey36", 0x5C5C5C),
    ("grey37", 0x5E5E5E),
    ("grey38", 0x616161),
    ("grey39", 0x636363),
    ("grey40", 0x666666),
    ("grey41", 0x696969),
    ("grey42", 0x6B6B6B),
    ("grey43", 0x6E6E6E),
    ("grey44", 0x707070),
    ("grey45", 0x737373),
    ("grey46", 0x757575),
    ("grey47", 0x787878),
    ("grey48", 0x7A7A7A),
    ("grey49", 0x7D7D7D),
    ("grey50", 0x7F7F7F),
    ("grey51", 0x828282),
    ("grey52", 0x858585),
    ("grey53", 0x878787),
    ("grey54", 0x8A8A8A),
    ("grey55", 0x8C8C8C),
    ("grey56", 0x8F8F8F),
    ("grey57", 0x919191),
    ("grey58", 0x949494),
    ("grey59", 0x969696),
    ("grey60", 0x999999),
    ("grey61", 0x9C9C9C),
    ("grey62", 0x9E9E9E),
    ("grey63", 0xA1A1A1),
    ("grey64", 0xA3A3A3),
    ("grey65", 0xA6A6A6),
    ("grey66", 0xA8A8A8),
    ("grey67", 0xABABAB),
    ("grey68", 0xADADAD),
    ("grey69", 0xB0B0B0),
    ("grey70", 0xB3B3B3),
    ("grey71", 0xB5B5B5),
    ("grey72", 0xB8B8B8),
    ("grey73", 0xBABABA),
    ("grey74", 0xBDBDBD),
    ("grey75", 0xBFBFBF),
    ("grey76", 0xC2C2C2),
    ("grey77", 0xC4C4C4),
    ("grey78", 0xC7C7C7),
    ("grey79", 0xC9C9C9),
    ("grey80", 0xCCCCCC),
    ("grey81", 0xCFCFCF),
    ("grey82", 0xD1D1D1),
    ("grey83", 0xD4D4D4),
    ("grey84", 0xD6D6D6),
    ("grey85", 0xD9D9D9),
    ("grey86", 0xDBDBDB),
    ("grey87", 0xDEDEDE),
    ("grey88", 0xE0E0E0),
    ("grey89", 0xE3E3E3),
    ("grey90", 0xE5E5E5),
    ("grey91", 0xE8E8E8),
    ("grey92", 0xEBEBEB),
    ("grey93", 0xEDEDED),
    ("grey94", 0xF0F0F0),
    ("grey95", 0xF2F2F2),
    ("grey96", 0xF5F5F5),
    ("grey97", 0xF7F7F7),
    ("grey98", 0xFAFAFA),
    ("grey99", 0xFCFCFC),
    ("grey100", 0xFFFFFF),
    ("honeydew", 0xF0FFF0),
    ("honeydew1", 0xF0FFF0),
    ("honeydew2", 0xE0EEE0),
    ("honeydew3", 0xC1CDC1),
    ("honeydew4", 0x838B83),
    ("hotpink", 0xB469FF),
    ("hotpink1", 0xB46EFF),
    ("hotpink2", 0xA76AEE),
    ("hotpink3", 0x9060CD),
    ("hotpink4", 0x623A8B),
    ("indianred", 0x5C5CCD),
    ("indianred1", 0x6A6AFF),
    ("indianred2", 0x6363EE),
    ("indianred3", 0x5555CD),
    ("indianred4", 0x3A3A8B),
    ("ivory", 0xF0FFFF),
    ("ivory1", 0xF0FFFF),
    ("ivory2", 0xE0EEEE),
    ("ivory3", 0xC1CDCD),
    ("ivory4", 0x838B8B),
    ("khaki", 0x8CE6F0),
    ("khaki1", 0x8FF6FF),
    ("khaki2", 0x85E6EE),
    ("khaki3", 0x73C6CD),
    ("khaki4", 0x4E868B),
    ("lavender", 0xFAE6E6),
    ("lavenderblush", 0xF5F0FF),
    ("lavenderblush1", 0xF5F0FF),
    ("lavenderblush2", 0xE5E0EE),
    ("lavenderblush3", 0xC5C1CD),
    ("lavenderblush4", 0x86838B),
    ("lawngreen", 0x00FC7C),
    ("lemonchiffon", 0xCDFAFF),
    ("lemonchiffon1", 0xCDFAFF),
    ("lemonchiffon2", 0xBFE9EE),
    ("lemonchiffon3", 0xA5C9CD),
    ("lemonchiffon4", 0x70898B),
    ("lightblue", 0xE6D8AD),
    ("lightblue1", 0xFFEFBF),
    ("lightblue2", 0xEEDFB2),
    ("lightblue3", 0xCDC09A),
    ("lightblue4", 0x8B8368),
    ("lightcoral", 0x8080F0),
    ("lightcyan", 0xFFFFE0),
    ("lightcyan1", 0xFFFFE0),
    ("lightcyan2", 0xEEEED1),
    ("lightcyan3", 0xCDCDB4),
    ("lightcyan4", 0x8B8B7A),
    ("lightgoldenrod", 0x82DDEE),
    ("lightgoldenrod1", 0x8BECFF),
    ("lightgoldenrod2", 0x82DCEE),
    ("lightgoldenrod3", 0x70BECD),
    ("lightgoldenrod4", 0x4C818B),
    ("lightgoldenrodyellow", 0xD2FAFA),
    ("lightgray", 0xD3D3D3),
    ("lightgreen", 0x90EE90),
    ("lightgrey", 0xD3D3D3),
    ("lightpink", 0xC1B6FF),
    ("lightpink1", 0xB9AEFF),
    ("lightpink2", 0xADA2EE),
    ("lightpink3", 0x958CCD),
    ("lightpink4", 0x655F8B),
    ("lightsalmon", 0x7AA0FF),
    ("lightsalmon1", 0x7AA0FF),
    ("lightsalmon2", 0x7295EE),
    ("lightsalmon3", 0x6281CD),
    ("lightsalmon4", 0x42578B),
    ("lightseagreen", 0xAAB220),
    ("lightskyblue", 0xFACE87),
    ("lightskyblue1", 0xFFE2B0),
    ("lightskyblue2", 0xEED3A4),
    ("lightskyblue3", 0xCDB68D),
    ("lightskyblue4", 0x8B7B60),
    ("lightslateblue", 0xFF7084),
    ("lightslategray", 0x998877),
    ("lightslategrey", 0x998877),
    ("lightsteelblue", 0xDEC4B0),
    ("lightsteelblue1", 0xFFE1CA),
    ("lightsteelblue2", 0xEED2BC),
    ("lightsteelblue3", 0xCDB5A2),
    ("lightsteelblue4", 0x8B7B6E),
    ("lightyellow", 0xE0FFFF),
    ("lightyellow1", 0xE0FFFF),
    ("lightyellow2", 0xD1EEEE),
    ("lightyellow3", 0xB4CDCD),
    ("lightyellow4", 0x7A8B8B),
    ("limegreen", 0x32CD32),
    ("linen", 0xE6F0FA),
    ("magenta", 0xFF00FF),
    ("magenta1", 0xFF00FF),
    ("magenta2", 0xEE00EE),
    ("magenta3", 0xCD00CD),
    ("magenta4", 0x8B008B),
    ("maroon", 0x6030B0),
    ("maroon1", 0xB334FF),
    ("maroon2", 0xA730EE),
    ("maroon3", 0x9029CD),
    ("maroon4", 0x621C8B),
    ("mediumaquamarine", 0xAACD66),
    ("mediumblue", 0xCD0000),
    ("mediumorchid", 0xD355BA),
    ("mediumorchid1", 0xFF66E0),
    ("mediumorchid2", 0xEE5FD1),
    ("mediumorchid3", 0xCD52B4),
    ("mediumorchid4", 0x8B377A),
    ("mediumpurple", 0xDB7093),
    ("mediumpurple1", 0xFF82AB),
    ("mediumpurple2", 0xEE799F),
    ("mediumpurple3", 0xCD6889),
    ("mediumpurple4", 0x8B475D),
    ("mediumseagreen", 0x71B33C),
    ("mediumslateblue", 0xEE687B),
    ("mediumspringgreen", 0x9AFA00),
    ("mediumturquoise", 0xCCD148),
    ("mediumvioletred", 0x8515C7),
    ("midnightblue", 0x701919),
    ("mintcream", 0xFAFFF5),
    ("mistyrose", 0xE1E4FF),
    ("mistyrose1", 0xE1E4FF),
    ("mistyrose2", 0xD2D5EE),
    ("mistyrose3", 0xB5B7CD),
    ("mistyrose4", 0x7B7D8B),
    ("moccasin", 0xB5E4FF),
    ("navajowhite", 0xADDEFF),
    ("navajowhite1", 0xADDEFF),
    ("navajowhite2", 0xA1CFEE),
    ("navajowhite3", 0x8BB3CD),
    ("navajowhite4", 0x5E798B),
    ("navy", 0x800000),
    ("navyblue", 0x800000),
    ("oldlace", 0xE6F5FD),
    ("olivedrab", 0x238E6B),
    ("olivedrab1", 0x3EFFC0),
    ("olivedrab2", 0x3AEEB3),
    ("olivedrab3", 0x32CD9A),
    ("olivedrab4", 0x228B69),
    ("orange", 0x00A5FF),
    ("orange1", 0x00A5FF),
    ("orange2", 0x009AEE),
    ("orange3", 0x0085CD),
    ("orange4", 0x005A8B),
    ("orangered", 0x0045FF),
    ("orangered1", 0x0045FF),
    ("orangered2", 0x0040EE),
    ("orangered3", 0x0037CD),
    ("orangered4", 0x00258B),
    ("orchid", 0xD670DA),
    ("orchid1", 0xFA83FF),
    ("orchid2", 0xE97AEE),
    ("orchid3", 0xC969CD),
    ("orchid4", 0x89478B),
    ("palegoldenrod", 0xAAE8EE),
    ("palegreen", 0x98FB98),
    ("palegreen1", 0x9AFF9A),
    ("palegreen2", 0x90EE90),
    ("palegreen3", 0x7CCD7C),
    ("palegreen4", 0x548B54),
    ("paleturquoise", 0xEEEEAF),
    ("paleturquoise1", 0xFFFFBB),
    ("paleturquoise2", 0xEEEEAE),
    ("paleturquoise3", 0xCDCD96),
    ("paleturquoise4", 0x8B8B66),
    ("palevioletred", 0x9370DB),
    ("palevioletred1", 0xAB82FF),
    ("palevioletred2", 0x9F79EE),
    ("palevioletred3", 0x8968CD),
    ("palevioletred4", 0x5D478B),
    ("papayawhip", 0xD5EFFF),
    ("peachpuff", 0xB9DAFF),
    ("peachpuff1", 0xB9DAFF),
    ("peachpuff2", 0xADCBEE),
    ("peachpuff3", 0x95AFCD),
    ("peachpuff4", 0x65778B),
    ("peru", 0x3F85CD),
    ("pink", 0xCBC0FF),
    ("pink1", 0xC5B5FF),
    ("pink2", 0xB8A9EE),
    ("pink3", 0x9E91CD),
    ("pink4", 0x6C638B),
    ("plum", 0xDDA0DD),
    ("plum1", 0xFFBBFF),
    ("plum2", 0xEEAEEE),
    ("plum3", 0xCD96CD),
    ("plum4", 0x8B668B),
    ("powderblue", 0xE6E0B0),
    ("purple", 0xF020A0),
    ("purple1", 0xFF309B),
    ("purple2", 0xEE2C91),
    ("purple3", 0xCD267D),
    ("purple4", 0x8B1A55),
    ("red", 0x0000FF),
    ("red1", 0x0000FF),
    ("red2", 0x0000EE),
    ("red3", 0x0000CD),
    ("red4", 0x00008B),
    ("rosybrown", 0x8F8FBC),
    ("rosybrown1", 0xC1C1FF),
    ("rosybrown2", 0xB4B4EE),
    ("rosybrown3", 0x9B9BCD),
    ("rosybrown4", 0x69698B),
    ("royalblue", 0xE16941),
    ("royalblue1", 0xFF7648),
    ("royalblue2", 0xEE6E43),
    ("royalblue3", 0xCD5F3A),
    ("royalblue4", 0x8B4027),
    ("saddlebrown", 0x13458B),
    ("salmon", 0x7280FA),
    ("salmon1", 0x698CFF),
    ("salmon2", 0x6282EE),
    ("salmon3", 0x5470CD),
    ("salmon4", 0x394C8B),
    ("sandybrown", 0x60A4F4),
    ("seagreen", 0x578B2E),
    ("seagreen1", 0x9FFF54),
    ("seagreen2", 0x94EE4E),
    ("seagreen3", 0x80CD43),
    ("seagreen4", 0x578B2E),
    ("seashell", 0xEEF5FF),
    ("seashell1", 0xEEF5FF),
    ("seashell2", 0xDEE5EE),
    ("seashell3", 0xBFC5CD),
    ("seashell4", 0x82868B),
    ("sienna", 0x2D52A0),
    ("sienna1", 0x4782FF),
    ("sienna2", 0x4279EE),
    ("sienna3", 0x3968CD),
    ("sienna4", 0x26478B),
    ("skyblue", 0xEBCE87),
    ("skyblue1", 0xFFCE87),
    ("skyblue2", 0xEEC07E),
    ("skyblue3", 0xCDA66C),
    ("skyblue4", 0x8B704A),
    ("slateblue", 0xCD5A6A),
    ("slateblue1", 0xFF6F83),
    ("slateblue2", 0xEE677A),
    ("slateblue3", 0xCD5969),
    ("slateblue4", 0x8B3C47),
    ("slategray", 0x908070),
    ("slategray1", 0xFFE2C6),
    ("slategray2", 0xEED3B9),
    ("slategray3", 0xCDB69F),
    ("slategray4", 0x8B7B6C),
    ("slategrey", 0x908070),
    ("snow", 0xFAFAFF),
    ("snow1", 0xFAFAFF),
    ("snow2", 0xE9E9EE),
    ("snow3", 0xC9C9CD),
    ("snow4", 0x89898B),
    ("springgreen", 0x7FFF00),
    ("springgreen1", 0x7FFF00),
    ("springgreen2", 0x76EE00),
    ("springgreen3", 0x66CD00),
    ("springgreen4", 0x458B00),
    ("steelblue", 0xB48246),
    ("steelblue1", 0xFFB863),
    ("steelblue2", 0xEEAC5C),
    ("steelblue3", 0xCD944F),
    ("steelblue4", 0x8B6436),
    ("tan", 0x8CB4D2),
    ("tan1", 0x4FA5FF),
    ("tan2", 0x499AEE),
    ("tan3", 0x3F85CD),
    ("tan4", 0x2B5A8B),
    ("thistle", 0xD8BFD8),
    ("thistle1", 0xFFE1FF),
    ("thistle2", 0xEED2EE),
    ("thistle3", 0xCDB5CD),
    ("thistle4", 0x8B7B8B),
    ("tomato", 0x4763FF),
    ("tomato1", 0x4763FF),
    ("tomato2", 0x425CEE),
    ("tomato3", 0x394FCD),
    ("tomato4", 0x26368B),
    ("turquoise", 0xD0E040),
    ("turquoise1", 0xFFF500),
    ("turquoise2", 0xEEE500),
    ("turquoise3", 0xCDC500),
    ("turquoise4", 0x8B8600),
    ("violet", 0xEE82EE),
    ("violetred", 0x9020D0),
    ("violetred1", 0x963EFF),
    ("violetred2", 0x8C3AEE),
    ("violetred3", 0x7832CD),
    ("violetred4", 0x52228B),
    ("wheat", 0xB3DEF5),
    ("wheat1", 0xBAE7FF),
    ("wheat2", 0xAED8EE),
    ("wheat3", 0x96BACD),
    ("wheat4", 0x667E8B),
    ("whitesmoke", 0xF5F5F5),
    ("yellow", 0x00FFFF),
    ("yellow1", 0x00FFFF),
    ("yellow2", 0x00EEEE),
    ("yellow3", 0x00CDCD),
    ("yellow4", 0x008B8B),
    ("yellowgreen", 0x32CD9A),
];
