//! 远程工具栏停靠/折叠/自动隐藏的纯逻辑（参照 RustDesk `remote_toolbar.dart`）。
//!
//! 与界面解耦的数学辅助便于单元测试：最近边缘吸附与 50 像素迟滞、
//! 保持抓取偏移的沿边拖动比例、折叠/展开图标与最小化工具栏显示器按钮显示条件。

use super::*;

/// 未固定工具栏在指针位于远程画面时自动折叠的延迟（RustDesk `_debouncerHide` 5000ms）。
pub const TOOLBAR_AUTO_HIDE_DELAY: Duration = Duration::from_secs(5);

/// 多边缘停靠时当前预览边缘的迟滞像素数（RustDesk `_switchHysteresisPx`）。
const EDGE_SWITCH_HYSTERESIS_PX: f32 = 50.0;

/// 把沿边位置比例钳制到 0..=1；非有限值回退居中（对齐 RustDesk `_clampToolbarFraction`）。
pub fn clamp_toolbar_fraction(fraction: f32) -> f32 {
    if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

/// 把 0..=1000 的千分比转换为 0.0..=1.0 的比例。
pub fn fraction_from_milli(milli: u16) -> f32 {
    (milli.min(1000) as f32) / 1000.0
}

/// 把 0.0..=1.0 的比例量化为 0..=1000 千分比（用于持久化与 `SessionAction`）。
pub fn fraction_to_milli(fraction: f32) -> u16 {
    (clamp_toolbar_fraction(fraction) * 1000.0).round() as u16
}

/// 根据指针位置选择最近停靠边缘。
///
/// 未开启多边缘停靠时始终返回顶部（RustDesk `_nearestToolbarEdge`）。
/// 开启时为当前边缘减去 50 像素距离迟滞，避免悬停在两边缘之间时抖动。
pub fn nearest_toolbar_edge(
    cursor: Pos2,
    screen: Rect,
    current: ToolbarEdge,
    multi_edge_enabled: bool,
) -> ToolbarEdge {
    if !multi_edge_enabled {
        return ToolbarEdge::Top;
    }
    let raw_dist = |edge: ToolbarEdge| match edge {
        ToolbarEdge::Top => cursor.y - screen.top(),
        ToolbarEdge::Bottom => screen.bottom() - cursor.y,
        ToolbarEdge::Left => cursor.x - screen.left(),
        ToolbarEdge::Right => screen.right() - cursor.x,
    };
    let mut winner = current;
    let mut best = f32::INFINITY;
    for edge in ToolbarEdge::ALL {
        let biased = if edge == current {
            raw_dist(edge) - EDGE_SWITCH_HYSTERESIS_PX
        } else {
            raw_dist(edge)
        };
        if biased < best {
            best = biased;
            winner = edge;
        }
    }
    winner
}

/// 按停靠边缘方向计算预览尺寸：水平边缘用长边作宽、短边作高，垂直边缘反之
/// （对齐 RustDesk `_toolbarSizeForEdge`）。
pub fn toolbar_size_for_edge(edge: ToolbarEdge, measured: egui::Vec2) -> egui::Vec2 {
    let long = measured.x.max(measured.y).max(1.0);
    let short = measured.x.min(measured.y).max(1.0);
    if edge.is_horizontal() {
        egui::vec2(long, short)
    } else {
        egui::vec2(short, long)
    }
}

/// 计算保持抓取偏移的沿边拖动比例（RustDesk `_fractionForAlignedDrag`）。
pub fn aligned_drag_fraction(
    cursor_along_edge: f32,
    grab_offset: f32,
    parent_extent: f32,
    toolbar_extent: f32,
) -> f32 {
    let travel = parent_extent - toolbar_extent;
    if travel <= 0.0 {
        return 0.5;
    }
    clamp_toolbar_fraction((cursor_along_edge - grab_offset) / travel)
}

/// 折叠/展开按钮的箭头图标（对齐 RustDesk `_toolbarCollapseIcon`）。
pub fn toolbar_collapse_icon(edge: ToolbarEdge, collapsed: bool) -> &'static str {
    match edge {
        ToolbarEdge::Top => {
            if collapsed {
                "▼"
            } else {
                "▲"
            }
        }
        ToolbarEdge::Bottom => {
            if collapsed {
                "▲"
            } else {
                "▼"
            }
        }
        ToolbarEdge::Left => {
            if collapsed {
                "▶"
            } else {
                "◀"
            }
        }
        ToolbarEdge::Right => {
            if collapsed {
                "◀"
            } else {
                "▶"
            }
        }
    }
}

/// 折叠后的最小化工具栏是否显示显示器切换按钮
/// （对齐 RustDesk `_MinimizedMonitorSwitchButton`：主工具栏开关、最小化开关与多显示器需同时满足）。
pub fn should_show_min_toolbar_monitor_switch(
    allow_main_toolbar: bool,
    allow_min_toolbar: bool,
    real_display_count: usize,
) -> bool {
    allow_main_toolbar && allow_min_toolbar && real_display_count > 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 工具栏比例换算与钳制() {
        assert_eq!(clamp_toolbar_fraction(-0.2), 0.0);
        assert_eq!(clamp_toolbar_fraction(1.5), 1.0);
        assert_eq!(clamp_toolbar_fraction(f32::NAN), 0.5);
        assert_eq!(fraction_to_milli(0.5), 500);
        assert_eq!(fraction_to_milli(1.9), 1000);
        assert_eq!(fraction_to_milli(f32::INFINITY), 500);
        assert_eq!(fraction_from_milli(500), 0.5);
        assert_eq!(fraction_from_milli(2000), 1.0);
    }

    #[test]
    fn 停靠边缘吸附与迟滞() {
        let screen = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1000.0, 800.0));
        // 未开启多边缘停靠时始终顶部
        assert_eq!(
            nearest_toolbar_edge(Pos2::new(990.0, 790.0), screen, ToolbarEdge::Top, false),
            ToolbarEdge::Top
        );
        // 明显靠近底部、右侧、左侧时切换
        assert_eq!(
            nearest_toolbar_edge(Pos2::new(500.0, 790.0), screen, ToolbarEdge::Top, true),
            ToolbarEdge::Bottom
        );
        assert_eq!(
            nearest_toolbar_edge(Pos2::new(995.0, 400.0), screen, ToolbarEdge::Top, true),
            ToolbarEdge::Right
        );
        assert_eq!(
            nearest_toolbar_edge(Pos2::new(5.0, 400.0), screen, ToolbarEdge::Top, true),
            ToolbarEdge::Left
        );
        // 当前顶部在距顶 40 像素、距左 50 像素附近保持顶部（迟滞 50）
        assert_eq!(
            nearest_toolbar_edge(Pos2::new(55.0, 30.0), screen, ToolbarEdge::Top, true),
            ToolbarEdge::Top
        );
        // 当前右侧时靠近右侧但距离略大仍受迟滞保持右侧
        assert_eq!(
            nearest_toolbar_edge(Pos2::new(930.0, 400.0), screen, ToolbarEdge::Right, true),
            ToolbarEdge::Right
        );
    }

    #[test]
    fn 预览尺寸按目标边缘交换长短轴() {
        let measured = egui::vec2(360.0, 40.0);
        assert_eq!(
            toolbar_size_for_edge(ToolbarEdge::Top, measured),
            egui::vec2(360.0, 40.0)
        );
        assert_eq!(
            toolbar_size_for_edge(ToolbarEdge::Bottom, measured),
            egui::vec2(360.0, 40.0)
        );
        assert_eq!(
            toolbar_size_for_edge(ToolbarEdge::Left, measured),
            egui::vec2(40.0, 360.0)
        );
        assert_eq!(
            toolbar_size_for_edge(ToolbarEdge::Right, measured),
            egui::vec2(40.0, 360.0)
        );
        // 已处于垂直方向时拖回水平边缘，长边仍作宽度
        let vertical = egui::vec2(42.0, 320.0);
        assert_eq!(
            toolbar_size_for_edge(ToolbarEdge::Top, vertical),
            egui::vec2(320.0, 42.0)
        );
        assert_eq!(
            toolbar_size_for_edge(ToolbarEdge::Left, vertical),
            egui::vec2(42.0, 320.0)
        );
    }

    #[test]
    fn 对齐拖动比例保持抓取偏移() {
        // 父宽 1000、工具栏宽 200、抓取点 50、指针 500 -> (500-50)/(1000-200)=0.5625
        let f = aligned_drag_fraction(500.0, 50.0, 1000.0, 200.0);
        assert!((f - 0.5625).abs() < 1e-6);
        // 超出两端钳制
        assert_eq!(aligned_drag_fraction(-100.0, 20.0, 1000.0, 200.0), 0.0);
        assert_eq!(aligned_drag_fraction(1200.0, 20.0, 1000.0, 200.0), 1.0);
        // 工具栏比可用空间还大时居中
        assert_eq!(aligned_drag_fraction(50.0, 10.0, 180.0, 200.0), 0.5);
    }

    #[test]
    fn 折叠图标与最小化显示器按钮条件() {
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Top, false), "▲");
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Top, true), "▼");
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Bottom, false), "▼");
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Bottom, true), "▲");
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Left, false), "◀");
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Left, true), "▶");
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Right, false), "▶");
        assert_eq!(toolbar_collapse_icon(ToolbarEdge::Right, true), "◀");

        assert!(!should_show_min_toolbar_monitor_switch(false, true, 2));
        assert!(!should_show_min_toolbar_monitor_switch(true, false, 2));
        assert!(!should_show_min_toolbar_monitor_switch(true, true, 1));
        assert!(should_show_min_toolbar_monitor_switch(true, true, 2));
    }
}
