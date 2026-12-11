//! K7: Force-directed Knowledge Map physics, camera, hit-testing, and GPU canvas renderer.

use crate::theme::ThemeMode;
use gpui::{
    App, Bounds, Corners, Edges, Hsla, PathBuilder, Pixels, Point, SharedString, TextRun, Window,
    hsla, point, px, quad, rgb, rgba, size,
};
use magni_core::{GraphEdgeKind, GraphNode, GraphNodeKind, KnowledgeMapResponse};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy)]
pub struct NodePos {
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
}

#[derive(Debug, Clone)]
pub struct KnowledgeMapState {
    pub graph: KnowledgeMapResponse,
    pub positions: Vec<NodePos>,
    pub pan: (f32, f32),
    pub zoom: f32,
    pub alpha: f32,
    pub hovered: Option<usize>,
    pub selected: Option<usize>,
    pub dragging_node: Option<usize>,
    pub panning: bool,
    pub last_mouse: Option<(f32, f32)>,
    pub last_bounds: Option<Bounds<Pixels>>,
    pub needs_fit: bool,
    // Layer & display toggles
    pub show_links: bool,
    pub show_topics: bool,
    pub show_similar: bool,
    pub show_orphans: bool,
    pub show_labels: bool,
}

impl Default for KnowledgeMapState {
    fn default() -> Self {
        Self {
            graph: KnowledgeMapResponse::default(),
            positions: Vec::new(),
            pan: (0.0, 0.0),
            zoom: 1.0,
            alpha: 0.0,
            hovered: None,
            selected: None,
            dragging_node: None,
            panning: false,
            last_mouse: None,
            last_bounds: None,
            needs_fit: true,
            show_links: true,
            show_topics: true,
            show_similar: true,
            show_orphans: true,
            show_labels: true,
        }
    }
}

impl KnowledgeMapState {
    /// Load a newly built graph, seed positions by community sector + outer orphan halo, and run
    /// warm-up physics iterations so the constellation opens pre-formed.
    pub fn load_graph(&mut self, graph: KnowledgeMapResponse) {
        let prev_selected_key = self
            .selected
            .and_then(|i| self.graph.nodes.get(i))
            .map(|n| (n.kind, n.full_path.clone(), n.label.clone()));

        let n = graph.nodes.len();
        let mut positions = vec![
            NodePos {
                x: 0.0,
                y: 0.0,
                vx: 0.0,
                vy: 0.0,
            };
            n
        ];

        // Partition into connected nodes vs. orphans (degree == 0).
        let mut connected: Vec<usize> = Vec::new();
        let mut orphans: Vec<usize> = Vec::new();
        for (i, node) in graph.nodes.iter().enumerate() {
            if node.degree == 0 {
                orphans.push(i);
            } else {
                connected.push(i);
            }
        }
        // Group connected nodes by (cluster, hub-first) so constellations open cleanly untangled.
        connected.sort_by(|&a, &b| {
            let na = &graph.nodes[a];
            let nb = &graph.nodes[b];
            na.cluster
                .cmp(&nb.cluster)
                .then_with(|| nb.degree.cmp(&na.degree))
        });

        let core_r = (connected.len() as f32).sqrt().max(2.0) * 38.0;
        let golden_angle = 2.3999632_f32;
        for (rank, &idx) in connected.iter().enumerate() {
            let node = &graph.nodes[idx];
            // High-degree hubs start closer to the center of their cluster sector.
            let frac = (rank as f32 + 0.5) / connected.len().max(1) as f32;
            let angle = frac * std::f32::consts::TAU + (node.cluster as f32 * 0.41);
            let r = if node.kind == GraphNodeKind::Topic {
                core_r * (0.28 + 0.42 * ((rank as f32 * golden_angle).sin().abs()))
            } else {
                core_r * (0.35 + 0.65 * frac.sqrt())
            };
            positions[idx].x = angle.cos() * r;
            positions[idx].y = angle.sin() * r;
        }

        // Orphans form a serene outer halo ring around the constellation.
        let halo_r = (core_r * 1.48).max(160.0);
        for (rank, &idx) in orphans.iter().enumerate() {
            let frac = rank as f32 / orphans.len().max(1) as f32;
            let angle = frac * std::f32::consts::TAU;
            let jitter = ((rank as f32 * golden_angle).sin()) * 14.0;
            positions[idx].x = angle.cos() * (halo_r + jitter);
            positions[idx].y = angle.sin() * (halo_r + jitter);
        }

        self.graph = graph;
        self.positions = positions;
        self.hovered = None;
        self.dragging_node = None;
        self.alpha = 1.0;
        self.needs_fit = true;

        // Restore selection if the same node still exists after a rebuild / AI refine.
        self.selected = prev_selected_key.and_then(|(kind, path, label)| {
            self.graph
                .nodes
                .iter()
                .position(|n| n.kind == kind && n.full_path == path && n.label == label)
        });

        // Warm-up iterations so the initial frame already looks structured and organic.
        let warmup = if n <= 250 { 90 } else { 45 };
        for _ in 0..warmup {
            self.step_physics();
        }
        // Keep a bit of gentle motion after load so it feels alive while settling.
        self.alpha = 0.28;
    }

    pub fn reheat(&mut self) {
        self.alpha = 0.9;
    }

    pub fn is_simulating(&self) -> bool {
        !self.positions.is_empty() && (self.alpha > 0.008 || self.dragging_node.is_some())
    }

    /// One tick of force-directed layout physics (repulsion + spring edges + center gravity +
    /// outer orphan halo ring).
    pub fn step_physics(&mut self) {
        let n = self.positions.len();
        if n == 0 {
            self.alpha = 0.0;
            return;
        }
        if self.alpha <= 0.006 && self.dragging_node.is_none() {
            self.alpha = 0.0;
            return;
        }

        let alpha = self.alpha.max(0.06);
        let mut fx = vec![0.0f32; n];
        let mut fy = vec![0.0f32; n];

        let connected_indices: Vec<usize> = self
            .graph
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.degree > 0)
            .map(|(i, _)| i)
            .collect();

        // 1. Repulsion among connected nodes (exact O(C^2) up to 450, spatial grid beyond).
        let rep_strength = 1800.0 * alpha;
        if connected_indices.len() <= 450 {
            for ai in 0..connected_indices.len() {
                let i = connected_indices[ai];
                let (xi, yi) = (self.positions[i].x, self.positions[i].y);
                let wi = 1.0 + (self.graph.nodes[i].degree as f32).sqrt() * 0.35;
                for &j in &connected_indices[ai + 1..] {
                    let dx = xi - self.positions[j].x;
                    let dy = yi - self.positions[j].y;
                    let dist_sq = dx * dx + dy * dy + 28.0;
                    let dist = dist_sq.sqrt();
                    let wj = 1.0 + (self.graph.nodes[j].degree as f32).sqrt() * 0.35;
                    let f = (rep_strength * wi * wj) / dist_sq;
                    let ux = dx / dist;
                    let uy = dy / dist;
                    fx[i] += ux * f;
                    fy[i] += uy * f;
                    fx[j] -= ux * f;
                    fy[j] -= uy * f;
                }
            }
        } else {
            // Spatial hash grid for large graphs (cell size 120px in world space).
            use std::collections::HashMap;
            let cell = 120.0f32;
            let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
            for &i in &connected_indices {
                let cx = (self.positions[i].x / cell).floor() as i32;
                let cy = (self.positions[i].y / cell).floor() as i32;
                grid.entry((cx, cy)).or_default().push(i);
            }
            for &i in &connected_indices {
                let (xi, yi) = (self.positions[i].x, self.positions[i].y);
                let cx = (xi / cell).floor() as i32;
                let cy = (yi / cell).floor() as i32;
                for ox in -1..=1 {
                    for oy in -1..=1 {
                        if let Some(bucket) = grid.get(&(cx + ox, cy + oy)) {
                            for &j in bucket {
                                if j <= i {
                                    continue;
                                }
                                let dx = xi - self.positions[j].x;
                                let dy = yi - self.positions[j].y;
                                let dist_sq = dx * dx + dy * dy + 28.0;
                                let dist = dist_sq.sqrt();
                                let f = rep_strength / dist_sq;
                                let ux = dx / dist;
                                let uy = dy / dist;
                                fx[i] += ux * f;
                                fy[i] += uy * f;
                                fx[j] -= ux * f;
                                fy[j] -= uy * f;
                            }
                        }
                    }
                }
            }
        }

        // 2. Spring attraction along edges.
        for e in &self.graph.edges {
            let i = e.source as usize;
            let j = e.target as usize;
            let dx = self.positions[j].x - self.positions[i].x;
            let dy = self.positions[j].y - self.positions[i].y;
            let dist = (dx * dx + dy * dy).sqrt().max(0.5);
            let (rest, k) = match e.kind {
                GraphEdgeKind::Tag => (52.0, 0.065),
                GraphEdgeKind::Link => (68.0, 0.08),
                GraphEdgeKind::Similar => (88.0, 0.032 * e.weight.clamp(0.25, 1.0)),
            };
            let force = (dist - rest) * k * alpha;
            let ux = dx / dist;
            let uy = dy / dist;
            fx[i] += ux * force;
            fy[i] += uy * force;
            fx[j] -= ux * force;
            fy[j] -= uy * force;
        }

        // 3. Center gravity for connected nodes, and outer halo ring constraint for orphans.
        let mut max_core_r = 110.0f32;
        for &i in &connected_indices {
            let (x, y) = (self.positions[i].x, self.positions[i].y);
            let pull = if self.graph.nodes[i].kind == GraphNodeKind::Topic {
                0.022 * alpha
            } else {
                0.014 * alpha
            };
            fx[i] -= x * pull;
            fy[i] -= y * pull;
            let r = (x * x + y * y).sqrt();
            if r > max_core_r {
                max_core_r = r;
            }
        }

        let target_halo = (max_core_r + 75.0).max(170.0);
        for (i, node) in self.graph.nodes.iter().enumerate() {
            if node.degree == 0 {
                let (x, y) = (self.positions[i].x, self.positions[i].y);
                let r = (x * x + y * y).sqrt().max(1.0);
                let diff = target_halo - r;
                fx[i] += (x / r) * diff * 0.08 * alpha;
                fy[i] += (y / r) * diff * 0.08 * alpha;
            }
        }

        // 4. Integrate with damping & max step clamp.
        let damping = 0.82f32;
        let max_v = 24.0f32;
        for i in 0..n {
            if self.dragging_node == Some(i) {
                self.positions[i].vx = 0.0;
                self.positions[i].vy = 0.0;
                continue;
            }
            let p = &mut self.positions[i];
            p.vx = (p.vx + fx[i]) * damping;
            p.vy = (p.vy + fy[i]) * damping;
            let speed = (p.vx * p.vx + p.vy * p.vy).sqrt();
            if speed > max_v {
                p.vx = p.vx / speed * max_v;
                p.vy = p.vy / speed * max_v;
            }
            p.x += p.vx;
            p.y += p.vy;
        }

        if self.dragging_node.is_none() {
            self.alpha *= 0.985;
            if self.alpha < 0.006 {
                self.alpha = 0.0;
            }
        }
    }

    pub fn fit_to_bounds(&mut self, bounds: Bounds<Pixels>) {
        if self.positions.is_empty() {
            self.pan = (0.0, 0.0);
            self.zoom = 1.0;
            self.needs_fit = false;
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for p in &self.positions {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
        let span_x = (max_x - min_x).max(120.0);
        let span_y = (max_y - min_y).max(120.0);
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();
        let pad = 90.0;
        let zx = ((bw - pad).max(120.0)) / span_x;
        let zy = ((bh - pad).max(120.0)) / span_y;
        self.zoom = zx.min(zy).clamp(0.18, 2.2);
        self.pan = (-(min_x + max_x) * 0.5, -(min_y + max_y) * 0.5);
        self.needs_fit = false;
    }

    pub fn world_to_screen(&self, wx: f32, wy: f32, bounds: Bounds<Pixels>) -> Point<Pixels> {
        let bx: f32 = bounds.origin.x.into();
        let by: f32 = bounds.origin.y.into();
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();
        let sx = bx + bw * 0.5 + (wx + self.pan.0) * self.zoom;
        let sy = by + bh * 0.5 + (wy + self.pan.1) * self.zoom;
        point(px(sx), px(sy))
    }

    pub fn screen_to_world(&self, pos: Point<Pixels>, bounds: Bounds<Pixels>) -> (f32, f32) {
        let sx: f32 = pos.x.into();
        let sy: f32 = pos.y.into();
        let bx: f32 = bounds.origin.x.into();
        let by: f32 = bounds.origin.y.into();
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();
        let wx = (sx - bx - bw * 0.5) / self.zoom - self.pan.0;
        let wy = (sy - by - bh * 0.5) / self.zoom - self.pan.1;
        (wx, wy)
    }

    /// Zoom around a screen-space cursor position so the point under the mouse stays anchored.
    pub fn zoom_at(&mut self, factor: f32, cursor: Point<Pixels>, bounds: Bounds<Pixels>) {
        let (wx_before, wy_before) = self.screen_to_world(cursor, bounds);
        self.zoom = (self.zoom * factor).clamp(0.15, 5.0);
        let (wx_after, wy_after) = self.screen_to_world(cursor, bounds);
        self.pan.0 += wx_after - wx_before;
        self.pan.1 += wy_after - wy_before;
    }

    pub fn hit_test(&self, pos: Point<Pixels>, bounds: Bounds<Pixels>) -> Option<usize> {
        let sx: f32 = pos.x.into();
        let sy: f32 = pos.y.into();
        let mut best: Option<(usize, f32)> = None;
        for (i, (node, p)) in self
            .graph
            .nodes
            .iter()
            .zip(&self.positions)
            .enumerate()
        {
            let sp = self.world_to_screen(p.x, p.y, bounds);
            let nx: f32 = sp.x.into();
            let ny: f32 = sp.y.into();
            let r = (node_radius(node) * self.zoom).clamp(5.0, 26.0) + 4.5;
            let dx = sx - nx;
            let dy = sy - ny;
            let d2 = dx * dx + dy * dy;
            if d2 <= r * r {
                let prefer = d2 - if node.kind == GraphNodeKind::Topic { 4.0 } else { 0.0 };
                if best.is_none_or(|(_, bd)| prefer < bd) {
                    best = Some((i, prefer));
                }
            }
        }
        best.map(|(i, _)| i)
    }

    /// Connected neighbor node indices + edge kind for the Inspector panel.
    pub fn neighbors(&self, idx: usize) -> Vec<(usize, GraphEdgeKind, f32)> {
        let id = idx as u32;
        let mut out = Vec::new();
        for e in &self.graph.edges {
            if e.source == id {
                out.push((e.target as usize, e.kind, e.weight));
            } else if e.target == id {
                out.push((e.source as usize, e.kind, e.weight));
            }
        }
        out.sort_by(|a, b| {
            let ord = |k: GraphEdgeKind| match k {
                GraphEdgeKind::Link => 0,
                GraphEdgeKind::Tag => 1,
                GraphEdgeKind::Similar => 2,
            };
            ord(a.1)
                .cmp(&ord(b.1))
                .then_with(|| b.2.total_cmp(&a.2))
        });
        out
    }

    /// Paint the entire Knowledge Map onto a GPUI canvas (`bounds`).
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        theme: ThemeMode,
        search_filter: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let dark = theme.is_dark();
        // Canvas backdrop (deep obsidian-teal inspired by classic knowledge maps, or clean light).
        let canvas_bg = if dark { 0x162026 } else { 0xF1F5F8 };
        window.paint_quad(quad(
            bounds,
            Corners::default(),
            rgb(canvas_bg),
            Edges::default(),
            Hsla::transparent_black(),
            gpui::BorderStyle::Solid,
        ));

        if self.positions.is_empty() {
            return;
        }

        // Precompute screen coordinates for every node.
        let screen: Vec<Point<Pixels>> = self
            .positions
            .iter()
            .map(|p| self.world_to_screen(p.x, p.y, bounds))
            .collect();

        // Active focus (hovered > selected) highlights its 1-hop neighborhood; search query
        // highlights matching nodes.
        let filter_lower = search_filter.trim().to_lowercase();
        let search_matches: HashSet<usize> = if filter_lower.is_empty() {
            HashSet::new()
        } else {
            self.graph
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| {
                    n.label.to_lowercase().contains(&filter_lower)
                        || n.auto_labels
                            .iter()
                            .any(|l| l.to_lowercase().contains(&filter_lower))
                        || n.manual_tags
                            .iter()
                            .any(|t| t.to_lowercase().contains(&filter_lower))
                        || n.rel_path
                            .as_deref()
                            .is_some_and(|r| r.to_lowercase().contains(&filter_lower))
                })
                .map(|(i, _)| i)
                .collect()
        };

        let focus = self.hovered.or(self.selected);
        let mut focus_set: HashSet<usize> = HashSet::new();
        if let Some(f) = focus {
            focus_set.insert(f);
            for e in &self.graph.edges {
                if e.source as usize == f {
                    focus_set.insert(e.target as usize);
                } else if e.target as usize == f {
                    focus_set.insert(e.source as usize);
                }
            }
        }
        let dimming = !focus_set.is_empty() || !search_matches.is_empty();
        let is_active_node = |idx: usize| -> bool {
            if !dimming {
                return true;
            }
            focus_set.contains(&idx) || search_matches.contains(&idx)
        };

        // 1. Batch edges by visual style into GPU `PathBuilder::stroke` draw calls.
        let mut pb_tag_normal = PathBuilder::stroke(px(0.85));
        let mut pb_link_normal = PathBuilder::stroke(px(1.15));
        let mut pb_sim_normal = PathBuilder::stroke(px(0.8));
        let mut pb_hi = PathBuilder::stroke(px(1.65));
        let (mut has_tag, mut has_link, mut has_sim, mut has_hi) = (false, false, false, false);

        for e in &self.graph.edges {
            let a = e.source as usize;
            let b = e.target as usize;
            let p1 = screen[a];
            let p2 = screen[b];
            // Quick viewport cull
            if !segment_in_bounds(p1, p2, bounds) {
                continue;
            }
            let hi = focus.is_some_and(|f| a == f || b == f);
            if hi {
                pb_hi.move_to(p1);
                pb_hi.line_to(p2);
                has_hi = true;
            } else {
                match e.kind {
                    GraphEdgeKind::Tag => {
                        pb_tag_normal.move_to(p1);
                        pb_tag_normal.line_to(p2);
                        has_tag = true;
                    }
                    GraphEdgeKind::Link => {
                        pb_link_normal.move_to(p1);
                        pb_link_normal.line_to(p2);
                        has_link = true;
                    }
                    GraphEdgeKind::Similar => {
                        pb_sim_normal.move_to(p1);
                        pb_sim_normal.line_to(p2);
                        has_sim = true;
                    }
                }
            }
        }

        let dim_mult = if dimming { 0.30 } else { 1.0 };
        if has_sim {
            if let Ok(path) = pb_sim_normal.build() {
                let c = if dark {
                    hsla(0.11, 0.40, 0.65, 0.30 * dim_mult)
                } else {
                    hsla(0.09, 0.45, 0.42, 0.28 * dim_mult)
                };
                window.paint_path(path, c);
            }
        }
        if has_tag {
            if let Ok(path) = pb_tag_normal.build() {
                let c = if dark {
                    hsla(0.51, 0.28, 0.68, 0.36 * dim_mult)
                } else {
                    hsla(0.54, 0.24, 0.45, 0.32 * dim_mult)
                };
                window.paint_path(path, c);
            }
        }
        if has_link {
            if let Ok(path) = pb_link_normal.build() {
                let c = if dark {
                    hsla(0.55, 0.68, 0.70, 0.58 * dim_mult)
                } else {
                    hsla(0.58, 0.65, 0.42, 0.55 * dim_mult)
                };
                window.paint_path(path, c);
            }
        }
        if has_hi {
            if let Ok(path) = pb_hi.build() {
                let c = if dark {
                    hsla(0.53, 0.80, 0.72, 0.88)
                } else {
                    hsla(0.58, 0.82, 0.44, 0.88)
                };
                window.paint_path(path, c);
            }
        }

        // 2. Paint nodes (documents first, then larger topic hubs on top!).
        let mut draw_order: Vec<usize> = (0..self.graph.nodes.len()).collect();
        draw_order.sort_by_key(|&i| match self.graph.nodes[i].kind {
            GraphNodeKind::Code => 0u8,
            GraphNodeKind::Document => 1u8,
            GraphNodeKind::Topic => 2u8,
        });

        for idx in draw_order {
            let node = &self.graph.nodes[idx];
            let sp = screen[idx];
            let r = (node_radius(node) * self.zoom).clamp(2.4, 24.0);
            if !circle_in_bounds(sp, r + 6.0, bounds) {
                continue;
            }
            let active = is_active_node(idx);
            let is_selected = self.selected == Some(idx);
            let is_hovered = self.hovered == Some(idx);

            let base_hex = node_color_hex(node, dark);
            let mut color: Hsla = rgb(base_hex).into();
            if !active {
                color.a = 0.22;
            }

            // Selection / hover outer halo ring
            if is_selected || is_hovered {
                let ring_r = r + if is_selected { 4.0 } else { 3.0 };
                let ring_bounds = Bounds::new(
                    point(sp.x - px(ring_r), sp.y - px(ring_r)),
                    size(px(ring_r * 2.0), px(ring_r * 2.0)),
                );
                let ring_bg = if is_selected {
                    rgba(0x38BDF844)
                } else {
                    rgba(0xFFFFFF2A)
                };
                let ring_border: Hsla = if is_selected {
                    rgb(0x38BDF8).into()
                } else {
                    rgb(0xF8FAFC).into()
                };
                window.paint_quad(quad(
                    ring_bounds,
                    Corners::all(px(ring_r)),
                    ring_bg,
                    Edges::all(px(1.5)),
                    ring_border,
                    gpui::BorderStyle::Solid,
                ));
            }

            let nb = Bounds::new(
                point(sp.x - px(r), sp.y - px(r)),
                size(px(r * 2.0), px(r * 2.0)),
            );
            window.paint_quad(quad(
                nb,
                Corners::all(px(r)),
                color,
                Edges::default(),
                Hsla::transparent_black(),
                gpui::BorderStyle::Solid,
            ));
        }

        // 3. Paint crisp labels for hubs, focused nodes, search matches, and zoomed-in docs.
        let font = window.text_style().font();
        let label_fg: Hsla = if dark {
            rgb(0xE2E8F0).into()
        } else {
            rgb(0x1E293B).into()
        };
        let label_muted: Hsla = if dark {
            hsla(0.58, 0.16, 0.78, 0.78)
        } else {
            hsla(0.58, 0.18, 0.28, 0.78)
        };

        let mut labeled = 0usize;
        let max_labels = 90usize;
        for (idx, node) in self.graph.nodes.iter().enumerate() {
            let is_focus = self.hovered == Some(idx) || self.selected == Some(idx);
            let is_match = search_matches.contains(&idx);
            let is_neighbor = focus.is_some() && focus_set.contains(&idx);
            let show = is_focus
                || is_match
                || is_neighbor
                || (self.show_labels
                    && labeled < max_labels
                    && (node.kind == GraphNodeKind::Topic
                        || (self.zoom >= 1.15 && node.degree >= 2)
                        || (self.zoom >= 1.65)));
            if !show {
                continue;
            }
            let sp = screen[idx];
            let r = (node_radius(node) * self.zoom).clamp(2.4, 24.0);
            if !circle_in_bounds(sp, r + 40.0, bounds) {
                continue;
            }
            let text_str: String = match node.label.char_indices().nth(26) {
                Some((b, _)) => format!("{}…", &node.label[..b]),
                None => node.label.clone(),
            };
            let font_size = if is_focus || node.kind == GraphNodeKind::Topic {
                px(11.5)
            } else {
                px(10.5)
            };
            let fg = if is_focus || is_match || node.kind == GraphNodeKind::Topic {
                label_fg
            } else {
                label_muted
            };
            let run = TextRun {
                len: text_str.len(),
                font: font.clone(),
                color: fg,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let shaped = window.text_system().shape_line(
                SharedString::from(text_str),
                font_size,
                &[run],
                None,
            );
            let w_px: f32 = shaped.width.into();
            let origin = point(sp.x - px(w_px * 0.5), sp.y + px(r + 3.0));
            // Subtle pill backing on focused/hovered/topic labels for crisp legibility over edges.
            if is_focus || is_match {
                let pill_bg = if dark {
                    rgba(0x0F172AD8)
                } else {
                    rgba(0xFFFFFFE2)
                };
                window.paint_quad(quad(
                    Bounds::new(
                        point(origin.x - px(4.0), origin.y - px(1.0)),
                        size(px(w_px + 8.0), px(15.0)),
                    ),
                    Corners::all(px(3.0)),
                    pill_bg,
                    Edges::default(),
                    Hsla::transparent_black(),
                    gpui::BorderStyle::Solid,
                ));
            }
            let _ = shaped.paint(origin, px(14.0), window, cx);
            labeled += 1;
        }
    }
}

pub fn node_radius(node: &GraphNode) -> f32 {
    match node.kind {
        GraphNodeKind::Topic => (5.5 + (node.degree as f32).sqrt() * 2.5).clamp(6.0, 17.0),
        GraphNodeKind::Document => (3.4 + (node.degree as f32).sqrt() * 0.95).clamp(3.4, 9.5),
        GraphNodeKind::Code => (3.0 + (node.degree as f32).sqrt() * 0.75).clamp(3.0, 7.5),
    }
}

/// Knowledge-map palette matching the organic red/gold/sage/cream constellation aesthetic.
pub fn node_color_hex(node: &GraphNode, dark: bool) -> u32 {
    const TOPIC_DARK: &[u32] = &[0xE85D5A, 0xE5A93C, 0x7BC96F, 0x4DB6AC, 0xBA68C8, 0x5C9CE6];
    const TOPIC_LIGHT: &[u32] = &[0xD93F3C, 0xC98212, 0x3D9443, 0x0F8B8D, 0x8E44AD, 0x2563EB];
    const DOC_DARK: &[u32] = &[0xEAE4CF, 0xA8D8B9, 0xF3D078, 0xF29B96, 0x9BC9F2, 0xD3BCEE];
    const DOC_LIGHT: &[u32] = &[0x475569, 0x2F855A, 0xB7791F, 0xC53030, 0x2B6CB0, 0x6B46C1];

    let idx = node.cluster as usize;
    match node.kind {
        GraphNodeKind::Topic => {
            let pal = if dark { TOPIC_DARK } else { TOPIC_LIGHT };
            pal[idx % pal.len()]
        }
        GraphNodeKind::Document => {
            if node.degree == 0 {
                return if dark { 0xD8D4BE } else { 0x94A3B8 };
            }
            let pal = if dark { DOC_DARK } else { DOC_LIGHT };
            pal[idx % pal.len()]
        }
        GraphNodeKind::Code => {
            if dark { 0x64B5F6 } else { 0x3B82F6 }
        }
    }
}

fn circle_in_bounds(p: Point<Pixels>, r: f32, b: Bounds<Pixels>) -> bool {
    let x: f32 = p.x.into();
    let y: f32 = p.y.into();
    let bx: f32 = b.origin.x.into();
    let by: f32 = b.origin.y.into();
    let bw: f32 = b.size.width.into();
    let bh: f32 = b.size.height.into();
    x + r >= bx && x - r <= bx + bw && y + r >= by && y - r <= by + bh
}

fn segment_in_bounds(p1: Point<Pixels>, p2: Point<Pixels>, b: Bounds<Pixels>) -> bool {
    let x1: f32 = p1.x.into();
    let y1: f32 = p1.y.into();
    let x2: f32 = p2.x.into();
    let y2: f32 = p2.y.into();
    let bx: f32 = b.origin.x.into();
    let by: f32 = b.origin.y.into();
    let bw: f32 = b.size.width.into();
    let bh: f32 = b.size.height.into();
    let min_x = x1.min(x2);
    let max_x = x1.max(x2);
    let min_y = y1.min(y2);
    let max_y = y1.max(y2);
    max_x >= bx && min_x <= bx + bw && max_y >= by && min_y <= by + bh
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::{GraphEdge, KnowledgeMapStats};

    #[test]
    fn layout_separates_connected_core_from_orphan_halo_and_settles() {
        let graph = KnowledgeMapResponse {
            nodes: vec![
                GraphNode {
                    id: 0,
                    kind: GraphNodeKind::Topic,
                    label: "#finance".into(),
                    full_path: None,
                    rel_path: None,
                    volume_id: None,
                    cluster: 0,
                    degree: 2,
                    auto_labels: vec![],
                    manual_tags: vec![],
                    summary: None,
                    ai_refined: false,
                },
                GraphNode {
                    id: 1,
                    kind: GraphNodeKind::Document,
                    label: "Q3".into(),
                    full_path: Some("C:/v/Q3.md".into()),
                    rel_path: Some("Q3.md".into()),
                    volume_id: None,
                    cluster: 0,
                    degree: 1,
                    auto_labels: vec!["finance".into()],
                    manual_tags: vec![],
                    summary: None,
                    ai_refined: false,
                },
                GraphNode {
                    id: 2,
                    kind: GraphNodeKind::Document,
                    label: "Q4".into(),
                    full_path: Some("C:/v/Q4.md".into()),
                    rel_path: Some("Q4.md".into()),
                    volume_id: None,
                    cluster: 0,
                    degree: 1,
                    auto_labels: vec!["finance".into()],
                    manual_tags: vec![],
                    summary: None,
                    ai_refined: false,
                },
                GraphNode {
                    id: 3,
                    kind: GraphNodeKind::Document,
                    label: "Orphan".into(),
                    full_path: Some("C:/v/Orphan.md".into()),
                    rel_path: Some("Orphan.md".into()),
                    volume_id: None,
                    cluster: 1,
                    degree: 0,
                    auto_labels: vec![],
                    manual_tags: vec![],
                    summary: None,
                    ai_refined: false,
                },
            ],
            edges: vec![
                GraphEdge { source: 0, target: 1, kind: GraphEdgeKind::Tag, weight: 0.8 },
                GraphEdge { source: 0, target: 2, kind: GraphEdgeKind::Tag, weight: 0.8 },
            ],
            stats: KnowledgeMapStats::default(),
        };
        let mut st = KnowledgeMapState::default();
        st.load_graph(graph);
        assert_eq!(st.positions.len(), 4);
        let r_hub = (st.positions[0].x.powi(2) + st.positions[0].y.powi(2)).sqrt();
        let r_orphan = (st.positions[3].x.powi(2) + st.positions[3].y.powi(2)).sqrt();
        assert!(r_orphan > r_hub + 50.0, "orphan should orbit outside core: orphan={r_orphan}, hub={r_hub}");
        assert_eq!(st.neighbors(0).len(), 2);
    }
}
