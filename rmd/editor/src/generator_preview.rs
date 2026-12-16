//! Live preview of procedural planet generation, as the game's
//! `rust_utils.dll` performs it, but rendered inside the editor.
//!
//! The generator definition (a `/datum/map_generator/planet_generator`
//! subtype) is read straight from the loaded codebase's object tree, so the
//! preview always matches the codebase: biome tables, turf types, flora,
//! fauna and features with their weights and densities, plus the mountain
//! threshold, Perlin zoom and cellular automaton settings.
//!
//! The algorithm itself is a faithful port of the native generator
//! (`rust-utils/src/planet_generator.rs`): the same seed splitting, the
//! same Perlin sampling and drift rolls, the same CA cave mask, and the
//! same spawn logic in the same RNG order, so a seed produces the same
//! planet the server would build.

use std::collections::HashMap;

use base::path::TreePath;
use base::types::{Identifier, ListEntry, Value};
use dmm::key::Key;
use dmm::{Map, Size, Tile};
use noise::{NoiseFn, Perlin};
use objtree::{ObjectTree, TypeId};
use prefab::Prefab;
use rand::distr::{Bernoulli, Distribution};
use rand::{Rng, RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::environment::Environment;

// ─── Heat / humidity bands (same thresholds as the native generator) ──────────

const SURFACE_HEAT_BOUNDS: [f64; 5] = [0.20, 0.40, 0.60, 0.65, 0.80];
const CAVE_HEAT_BOUNDS: [f64; 3] = [0.25, 0.50, 0.75];
const HUMIDITY_BOUNDS: [f64; 4] = [0.20, 0.40, 0.60, 0.80];

fn noise_to_index(value: f64, bounds: &[f64]) -> usize {
    for (i, &b) in bounds.iter().enumerate() {
        if value < b {
            return i;
        }
    }
    bounds.len()
}

// ─── Generator discovery and config (read from the object tree) ───────────────

/// A planet generator subtype discovered in the object tree.
#[derive(Debug, Clone)]
pub struct GeneratorInfo {
    /// Full datum path, e.g. `/datum/map_generator/planet_generator/rocky`.
    pub path: String,
    pub id: TypeId,
}

pub fn generators(tree: &ObjectTree) -> Vec<GeneratorInfo> {
    let Some(root) = tree.id_of(&TreePath::parse("/datum/map_generator/planet_generator")) else {
        return Vec::new();
    };
    tree.descendants(root)
        .into_iter()
        .filter_map(|id| {
            let decl = tree.get(id)?;
            // A usable generator overrides at least one biome table on the
            // type itself with a constant list (intermediate grouping
            // parents define none).
            let has_table = ["biome_table", "cave_biome_table"].iter().any(|name| {
                tree.var_declaration(id, &Identifier::from(*name))
                    .is_some_and(|(owner, var)| owner.id == id && matches!(var.value, Value::List(_)))
            });
            has_table.then(|| GeneratorInfo {
                path: decl.path.to_string(),
                id,
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
struct SpawnEntry {
    path: TreePath,
    weight: u32,
}

#[derive(Debug, Clone, Default)]
struct BiomeDef {
    open_turf: Option<TreePath>,
    closed_turf: Option<TreePath>,
    flora_chance: f64,
    flora: Vec<SpawnEntry>,
    feature_chance: f64,
    features: Vec<SpawnEntry>,
    fauna_chance: f64,
    fauna: Vec<SpawnEntry>,
    mob_exclusion_radius: usize,
    feature_exclusion_radius: usize,
}

/// One generator profile resolved from the tree: everything the native side
/// receives in its JSON config, in the same shape.
#[derive(Debug, Clone)]
pub struct GeneratorConfig {
    mountain_height: f64,
    perlin_zoom: f64,
    ca_closed_chance: u32,
    ca_iterations: u32,
    ca_birth_limit: u32,
    ca_death_limit: u32,
    surface_area: TreePath,
    cave_area: TreePath,
    biome_defs: Vec<(TypeId, BiomeDef)>,
    surface_table: Vec<Vec<Option<TypeId>>>,
    cave_table: Vec<Vec<Option<TypeId>>>,
}

fn var<'a>(tree: &'a ObjectTree, id: TypeId, name: &str) -> Option<&'a Value> {
    tree.var_inherited(id, &Identifier::from(name)).map(|var| &var.value)
}

fn as_path(value: Option<&Value>) -> Option<TreePath> {
    match value {
        Some(Value::Path(path)) => Some(path.clone()),
        _ => None,
    }
}

fn as_f64(value: Option<&Value>, fallback: f64) -> f64 {
    value.and_then(Value::as_num).map(f64::from).unwrap_or(fallback)
}

pub fn config(tree: &ObjectTree, generator: TypeId) -> Result<GeneratorConfig, String> {
    let surface_table =
        table(tree, generator, "biome_table").ok_or_else(|| "the generator defines no biome_table".to_string())?;
    let cave_table = table(tree, generator, "cave_biome_table").unwrap_or_default();

    let mut biome_ids: Vec<TypeId> = surface_table
        .iter()
        .flatten()
        .chain(cave_table.iter().flatten())
        .filter_map(|entry| *entry)
        .collect();
    biome_ids.sort_by_key(|&id| id.0);
    biome_ids.dedup_by_key(|&mut id| id);

    let biome_defs = biome_ids
        .into_iter()
        .map(|id| biome_def(tree, id).map(|def| (id, def)))
        .collect::<Result<Vec<_>, _>>()?;
    if biome_defs.is_empty() {
        return Err("the generator has no usable biomes".to_string());
    }

    Ok(GeneratorConfig {
        mountain_height: as_f64(var(tree, generator, "mountain_height"), 0.80),
        perlin_zoom: as_f64(var(tree, generator, "perlin_zoom"), 65.0).max(1.0),
        ca_closed_chance: as_f64(var(tree, generator, "initial_closed_chance"), 45.0) as u32,
        ca_iterations: as_f64(var(tree, generator, "smoothing_iterations"), 20.0) as u32,
        ca_birth_limit: as_f64(var(tree, generator, "birth_limit"), 4.0) as u32,
        ca_death_limit: as_f64(var(tree, generator, "death_limit"), 3.0) as u32,
        surface_area: as_path(var(tree, generator, "primary_area_type"))
            .unwrap_or_else(|| TreePath::parse("/area/planet")),
        cave_area: as_path(var(tree, generator, "cave_area_type"))
            .unwrap_or_else(|| TreePath::parse("/area/planet/cave")),
        biome_defs,
        surface_table,
        cave_table,
    })
}

/// Reads `var/<name> = list("coldest" = list("lowest_humidity" = /datum/biome/...))`.
/// The heat/humidity keys are string defines, so only the entry ORDER of the
/// association lists matters — that is the order the native side flattens by.
fn table(tree: &ObjectTree, generator: TypeId, name: &str) -> Option<Vec<Vec<Option<TypeId>>>> {
    let value = var(tree, generator, name)?;
    let Value::List(rows) = value else {
        return None;
    };
    let mut out = Vec::new();
    for entry in rows {
        let Some(Value::List(row)) = entry.value.as_ref() else {
            continue;
        };
        let mut cells = Vec::new();
        for cell in row {
            if let Some(Value::Path(biome)) = &cell.value {
                cells.push(tree.id_of(biome));
            }
        }
        out.push(cells);
    }
    (!out.is_empty()).then_some(out)
}

fn biome_def(tree: &ObjectTree, id: TypeId) -> Result<BiomeDef, String> {
    let name = tree.get(id).map(|decl| decl.path.to_string()).unwrap_or_default();
    let def = BiomeDef {
        open_turf: as_path(var(tree, id, "open_turf_type")),
        closed_turf: as_path(var(tree, id, "closed_turf_type")),
        flora_chance: as_f64(var(tree, id, "flora_density"), 0.0),
        flora: spawn_list(var(tree, id, "flora_types")),
        feature_chance: as_f64(var(tree, id, "feature_density"), 0.0),
        features: spawn_list(var(tree, id, "feature_types")),
        fauna_chance: as_f64(var(tree, id, "fauna_density"), 0.0),
        fauna: spawn_list(var(tree, id, "fauna_types")),
        mob_exclusion_radius: as_f64(var(tree, id, "mob_exclusion_radius"), 12.0) as usize,
        feature_exclusion_radius: as_f64(var(tree, id, "feature_exclusion_radius"), 7.0) as usize,
    };
    if def.open_turf.is_none() && def.closed_turf.is_none() {
        Err(format!("{name} has no open or closed turf type"))
    } else {
        Ok(def)
    }
}

/// `list(/obj/structure/flora/rock = 6, ...)` → weighted entries. Weights of 1
/// are omitted in DM (`list(/a, /b)`); unweighted entries weigh 1.
fn spawn_list(value: Option<&Value>) -> Vec<SpawnEntry> {
    let Some(Value::List(entries)) = value else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|ListEntry { key, value }| {
            let Value::Path(path) = key else {
                return None;
            };
            let weight = match value {
                None | Some(Value::Null) => 1,
                Some(Value::Num(n)) if *n >= 1.0 => *n as u32,
                _ => 1,
            };
            Some(SpawnEntry {
                path: path.clone(),
                weight,
            })
        })
        .collect()
}

// ─── Preview generation (port of the native algorithm) ────────────────────────

/// Knobs the dialog exposes on top of the codebase profile.
#[derive(Debug, Clone, Copy)]
pub struct PreviewOptions {
    pub width: u32,
    pub height: u32,
    pub z_levels: u32,
    pub seed: u64,
    /// When false, skip flora/features/fauna and preview terrain only.
    pub populate: bool,
}

pub fn generate(environment: &Environment, generator: TypeId, options: PreviewOptions) -> Result<Map, String> {
    let tree = &environment.tree;
    let cfg = config(tree, generator)?;
    let default_biome = cfg.biome_defs[0].0;

    let mut rng = ChaCha8Rng::seed_from_u64(options.seed);
    // Same seed split as the native generator: three independent fields.
    let height_perlin = Perlin::new((options.seed & 0xFFFF_FFFF).max(1) as u32);
    let heat_perlin = Perlin::new((options.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) & 0xFFFF_FFFF).max(1) as u32);
    let humidity_perlin = Perlin::new((options.seed.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) & 0xFFFF_FFFF).max(1) as u32);

    let width = options.width.max(1) as usize;
    let height = options.height.max(1) as usize;
    let z_levels = options.z_levels.max(1) as usize;

    let mut map = Map::new(Size {
        x: width as u32,
        y: height as u32,
        z: z_levels as u32,
    });
    // Intern one tile per (turf, spawn, area) combination; the map
    // dictionary deduplicates identical tiles for us.
    let mut tile_of: HashMap<(String, Option<String>, String), Key> = HashMap::new();
    let areas = [cfg.surface_area.clone(), cfg.cave_area.clone()];

    for z in 1..=z_levels {
        let is_surface = z == z_levels;
        let ca_grid = cave_layout(
            width,
            height,
            cfg.ca_closed_chance as f64 / 100.0,
            cfg.ca_iterations as usize,
            cfg.ca_birth_limit as usize,
            cfg.ca_death_limit as usize,
            &mut rng,
        );

        let mut placed_mobs: Vec<(usize, usize)> = Vec::new();
        let mut placed_features: Vec<(usize, usize)> = Vec::new();

        for y in 0..height {
            for x in 0..width {
                let zoom = cfg.perlin_zoom;
                let drift_x = (x as f64 + rng.random_range(-1.0..=1.0)) / zoom;
                let drift_y = (y as f64 + rng.random_range(-1.0..=1.0)) / zoom;

                let height_val = perlin_scaled(&height_perlin, drift_x, drift_y);
                let heat_val = perlin_scaled(&heat_perlin, drift_x, drift_y);
                let humid_val = perlin_scaled(&humidity_perlin, drift_x, drift_y);

                // The mountain threshold only selects mountain tiles ON the
                // surface; every level below it is a full cave.
                let is_cave = !is_surface || height_val > cfg.mountain_height;
                let table = if is_cave { &cfg.cave_table } else { &cfg.surface_table };
                let heat_idx = noise_to_index(
                    heat_val,
                    if is_cave {
                        &CAVE_HEAT_BOUNDS
                    } else {
                        &SURFACE_HEAT_BOUNDS
                    },
                );
                let humid_idx = noise_to_index(humid_val, &HUMIDITY_BOUNDS);

                let biome_id = table
                    .get(heat_idx)
                    .and_then(|row| row.get(humid_idx))
                    .copied()
                    .flatten()
                    .unwrap_or(default_biome);
                let Some((_, biome)) = cfg.biome_defs.iter().find(|(id, _)| *id == biome_id) else {
                    return Err("biome definition is missing".to_string());
                };

                let is_wall = is_cave && ca_grid[y * width + x] == WALL;
                let turf = if is_wall {
                    biome.closed_turf.clone()
                } else {
                    biome.open_turf.clone()
                };
                if turf.is_none() {
                    return Err(format!(
                        "biome {} has no {} turf type",
                        tree.get(biome_id).map(|decl| decl.path.to_string()).unwrap_or_default(),
                        if is_wall { "closed" } else { "open" }
                    ));
                }
                let area = if is_surface { &areas[0] } else { &areas[1] };

                let mut spawn: Option<TreePath> = None;
                if options.populate && !is_wall {
                    // The rolls happen in the exact order and conditions of
                    // the native generator, so RNG streams stay identical.
                    if biome.flora_chance > 0.0
                        && !biome.flora.is_empty()
                        && rng.random_range(0.0..100.0) < biome.flora_chance
                    {
                        spawn = Some(pick_weighted(&biome.flora, &mut rng));
                    }

                    if spawn.is_none()
                        && biome.feature_chance > 0.0
                        && !biome.features.is_empty()
                        && rng.random_range(0.0..100.0) < biome.feature_chance
                        && !placed_features
                            .iter()
                            .any(|&(fx, fy)| chebyshev(x, y, fx, fy) <= biome.feature_exclusion_radius)
                    {
                        spawn = Some(pick_weighted(&biome.features, &mut rng));
                        placed_features.push((x, y));
                    }

                    if spawn.is_none()
                        && biome.fauna_chance > 0.0
                        && !biome.fauna.is_empty()
                        && rng.random_range(0.0..100.0) < biome.fauna_chance
                        && !placed_mobs
                            .iter()
                            .any(|&(mx, my)| chebyshev(x, y, mx, my) <= biome.mob_exclusion_radius)
                    {
                        spawn = Some(pick_weighted(&biome.fauna, &mut rng));
                        placed_mobs.push((x, y));
                    }
                }

                let cache_key = (
                    turf.as_ref().map(ToString::to_string).unwrap_or_default(),
                    spawn.as_ref().map(ToString::to_string),
                    area.to_string(),
                );
                let key = *tile_of.entry(cache_key).or_insert_with(|| {
                    let mut tile: Tile = Vec::with_capacity(3);
                    if let Some(turf) = &turf {
                        tile.push(Prefab::new(turf.clone()));
                    }
                    if let Some(spawn) = &spawn {
                        tile.push(Prefab::new(spawn.clone()));
                    }
                    tile.push(Prefab::new(area.clone()));
                    map.intern_tile(tile)
                });
                // DM counts y from the bottom; the map grid is [z][y][x].
                map.grid[z - 1][height - 1 - y][x] = key;
            }
        }
    }

    Ok(map)
}

fn perlin_scaled(perlin: &Perlin, x: f64, y: f64) -> f64 {
    let unscaled = perlin.get([x, y]);
    let scaled = (unscaled * 2.0_f64.sqrt() + 1.0) / 2.0;
    scaled.clamp(0.0, 1.0)
}

fn pick_weighted(entries: &[SpawnEntry], rng: &mut impl Rng) -> TreePath {
    if entries.len() == 1 {
        return entries[0].path.clone();
    }
    let total: u32 = entries.iter().map(|e| e.weight).sum();
    if total == 0 {
        return entries[0].path.clone();
    }
    let mut pick = rng.random_range(0..total);
    for entry in entries {
        if pick < entry.weight {
            return entry.path.clone();
        }
        pick -= entry.weight;
    }
    entries[0].path.clone()
}

/// Chebyshev distance — matches DM's `get_dist()`.
fn chebyshev(x1: usize, y1: usize, x2: usize, y2: usize) -> usize {
    let dx = (x1 as i64 - x2 as i64).unsigned_abs();
    let dy = (y1 as i64 - y2 as i64).unsigned_abs();
    dx.max(dy) as usize
}

// ─── Cellular automaton (same steps as the native generator) ──────────────────

const WALL: u8 = 0;
const FLOOR: u8 = 1;

fn cave_layout(
    width: usize, height: usize, closed_chance: f64, iterations: usize, birth_limit: usize, death_limit: usize,
    rng: &mut impl Rng,
) -> Vec<u8> {
    let mut grid = vec![FLOOR; width * height];
    if let Ok(prob) = Bernoulli::new(closed_chance.clamp(0.0, 1.0)) {
        for cell in grid.iter_mut() {
            if prob.sample(rng) {
                *cell = WALL;
            }
        }
    }

    for _ in 0..iterations {
        grid = ca_step(&grid, width, height, birth_limit, death_limit);
    }

    // The native generator keeps a one-tile open border so the planet edge
    // is never sealed by rock.
    for y in 0..height {
        for x in 0..width {
            if x == 0 || y == 0 || x + 1 == width || y + 1 == height {
                grid[y * width + x] = FLOOR;
            }
        }
    }

    keep_largest_region(&mut grid, width, height);
    grid
}

fn ca_step(grid: &[u8], width: usize, height: usize, birth_limit: usize, death_limit: usize) -> Vec<u8> {
    let mut new_grid = vec![WALL; grid.len()];
    for y in 0..height {
        for x in 0..width {
            let neighbors = count_wall_neighbors(grid, width, height, x, y);
            let idx = y * width + x;
            if grid[idx] == WALL {
                new_grid[idx] = if neighbors >= death_limit { WALL } else { FLOOR };
            } else {
                new_grid[idx] = if neighbors > birth_limit { WALL } else { FLOOR };
            }
        }
    }
    new_grid
}

fn count_wall_neighbors(grid: &[u8], width: usize, height: usize, x: usize, y: usize) -> usize {
    let mut count = 0;
    for dy in -1i32..=1 {
        for dx in -1i32..=1 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = x as i32 + dx;
            let ny = y as i32 + dy;
            if nx >= 0
                && nx < width as i32
                && ny >= 0
                && ny < height as i32
                && grid[ny as usize * width + nx as usize] == WALL
            {
                count += 1;
            }
        }
    }
    count
}

fn keep_largest_region(grid: &mut [u8], width: usize, height: usize) {
    let mut visited = vec![false; grid.len()];
    let mut best_start: Option<(usize, usize)> = None;
    let mut best_size = 0;

    for y in 0..height {
        for x in 0..width {
            let idx = y * width + x;
            if grid[idx] == FLOOR && !visited[idx] {
                let size = flood_fill_size(grid, width, height, x, y, &mut visited);
                if size > best_size {
                    best_size = size;
                    best_start = Some((x, y));
                }
            }
        }
    }

    if let Some((sx, sy)) = best_start {
        let mut keep = vec![false; grid.len()];
        flood_fill_mark(grid, width, height, sx, sy, &mut keep);
        for (i, cell) in grid.iter_mut().enumerate() {
            if *cell == FLOOR && !keep[i] {
                *cell = WALL;
            }
        }
    }
}

fn flood_fill_size(grid: &[u8], width: usize, height: usize, x: usize, y: usize, visited: &mut [bool]) -> usize {
    let mut stack = vec![(x, y)];
    let mut size = 0;
    visited[y * width + x] = true;
    while let Some((x, y)) = stack.pop() {
        size += 1;
        for (nx, ny) in neighbors(x, y, width, height) {
            let idx = ny * width + nx;
            if grid[idx] == FLOOR && !visited[idx] {
                visited[idx] = true;
                stack.push((nx, ny));
            }
        }
    }
    size
}

fn flood_fill_mark(grid: &[u8], width: usize, height: usize, x: usize, y: usize, keep: &mut [bool]) {
    let mut stack = vec![(x, y)];
    keep[y * width + x] = true;
    while let Some((x, y)) = stack.pop() {
        for (nx, ny) in neighbors(x, y, width, height) {
            let idx = ny * width + nx;
            if grid[idx] == FLOOR && !keep[idx] {
                keep[idx] = true;
                stack.push((nx, ny));
            }
        }
    }
}

fn neighbors(x: usize, y: usize, width: usize, height: usize) -> impl Iterator<Item = (usize, usize)> {
    const DELTAS: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
    DELTAS
        .into_iter()
        .filter_map(move |(dx, dy)| {
            let nx = x as i32 + dx;
            let ny = y as i32 + dy;
            (nx >= 0 && nx < width as i32 && ny >= 0 && ny < height as i32).then_some((nx as usize, ny as usize))
        })
        .collect::<Vec<_>>()
        .into_iter()
}

// ─── Dialog ───────────────────────────────────────────────────────────────────

use crate::document::MapDocument;
use crate::frontend::dialog::{MODAL_FLAGS, SAVE_ERROR_COLOR};
use crate::session::Session;
use dear_imgui_rs::{DragFlags, Ui};
use ui::widgets::{DialogButton, begin_centered_modal, dialog_buttons};

pub(crate) const GENERATE_PREVIEW_POPUP: &str = "Generate planet preview##generate-preview";

const GENERATOR_ROOT: &str = "/datum/map_generator/planet_generator";

#[derive(Debug, Clone)]
pub(crate) struct GeneratePreviewDialog {
    generators: Vec<GeneratorInfo>,
    selected: usize,
    seed: f64,
    width: f64,
    height: f64,
    z_levels: f64,
    populate: bool,
    error: Option<String>,
}

impl GeneratePreviewDialog {
    pub(crate) fn new(session: &Session) -> Self {
        Self {
            generators: session.tree().map(generators).unwrap_or_default(),
            selected: 0,
            seed: 1234.0,
            width: 96.0,
            height: 96.0,
            z_levels: 3.0,
            populate: true,
            error: None,
        }
    }
}

fn short_name(path: &str) -> &str {
    path.strip_prefix(GENERATOR_ROOT)
        .unwrap_or(path)
        .trim_start_matches('/')
}

/// Draws the modal; returns true when a preview document was created.
pub(crate) fn draw_generate_preview_dialog(
    ui: &Ui, session: &mut Session, dialog: &mut Option<GeneratePreviewDialog>,
) -> bool {
    let Some(state) = dialog.as_mut() else {
        return false;
    };
    let Some(_modal) = begin_centered_modal(ui, GENERATE_PREVIEW_POPUP, MODAL_FLAGS) else {
        return false;
    };

    let mut generated = false;

    if state.generators.is_empty() {
        ui.text_wrapped(
            "No planet generators found. The codebase needs /datum/map_generator/planet_generator \
             subtypes that override biome_table.",
        );
    } else {
        state.selected = state.selected.min(state.generators.len() - 1);
        let current = short_name(&state.generators[state.selected].path);
        ui.text("Generator");
        if let Some(_combo) = ui.begin_combo("##preview-generator", current) {
            for (index, info) in state.generators.iter().enumerate() {
                if ui
                    .selectable_config(short_name(&info.path))
                    .selected(state.selected == index)
                    .build()
                {
                    state.selected = index;
                }
            }
        }

        ui.text("Seed");
        ui.set_next_item_width(ui.content_region_avail()[0]);
        ui.drag_config("##preview-seed")
            .range(0.0, u32::MAX as f64)
            .flags(DragFlags::ALWAYS_CLAMP)
            .build(ui, &mut state.seed);
        ui.same_line();
        if ui.button("Random##preview-seed") {
            state.seed = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
                % 1_000_000) as f64;
        }

        for (label, id, value, max) in [
            ("Width", "##preview-width", &mut state.width, 255.0),
            ("Height", "##preview-height", &mut state.height, 255.0),
            ("Z levels", "##preview-z", &mut state.z_levels, 8.0),
        ] {
            ui.text(label);
            ui.set_next_item_width(ui.content_region_avail()[0]);
            ui.drag_config(id)
                .range(1.0, max)
                .flags(DragFlags::ALWAYS_CLAMP)
                .build(ui, value);
        }

        ui.checkbox("Populate flora, features and fauna", &mut state.populate);
    }

    if let Some(error) = state.error.as_deref() {
        ui.text_colored(SAVE_ERROR_COLOR, error);
    }

    let can_generate = !state.generators.is_empty();
    let pressed = dialog_buttons(
        ui,
        &[
            DialogButton::cancel("Cancel"),
            DialogButton::primary("Generate").enabled(can_generate),
        ],
        true,
    );

    if pressed == Some(0) {
        ui.close_current_popup();
        *dialog = None;
    } else if can_generate && pressed == Some(1) {
        let info = state.generators[state.selected].clone();
        let options = PreviewOptions {
            width: state.width.max(1.0) as u32,
            height: state.height.max(1.0) as u32,
            z_levels: state.z_levels.max(1.0) as u32,
            seed: state.seed.max(0.0) as u64,
            populate: state.populate,
        };
        let Some(environment) = session.state.environment.clone() else {
            state.error = Some("no codebase is loaded".to_string());
            return generated;
        };
        match generate(&environment, info.id, options) {
            Ok(map) => {
                let mut document = MapDocument::new(map, 1);
                document.set_read_only(true);
                session.activate_document(document);
                generated = true;
                ui.close_current_popup();
                *dialog = None;
            },
            Err(error) => state.error = Some(error),
        }
    }

    generated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_to_index_matches_native_bands() {
        assert_eq!(noise_to_index(0.10, &SURFACE_HEAT_BOUNDS), 0);
        assert_eq!(noise_to_index(0.30, &SURFACE_HEAT_BOUNDS), 1);
        assert_eq!(noise_to_index(0.64, &SURFACE_HEAT_BOUNDS), 3);
        assert_eq!(noise_to_index(0.58, &SURFACE_HEAT_BOUNDS), 2);
        assert_eq!(noise_to_index(0.90, &SURFACE_HEAT_BOUNDS), 5);
        assert_eq!(noise_to_index(0.60, &CAVE_HEAT_BOUNDS), 2);
        assert_eq!(noise_to_index(0.40, &CAVE_HEAT_BOUNDS), 1);
    }

    #[test]
    fn cave_layout_keeps_one_region_and_open_border() {
        let mut rng = ChaCha8Rng::seed_from_u64(7);
        let grid = cave_layout(48, 48, 0.45, 20, 4, 3, &mut rng);
        let mut open = 0;
        let mut regions = 0;
        let mut visited = vec![false; grid.len()];
        for y in 0..48 {
            for x in 0..48 {
                let idx = y * 48 + x;
                if grid[idx] == FLOOR && !visited[idx] {
                    regions += 1;
                    flood_fill_size(&grid, 48, 48, x, y, &mut visited);
                }
                if grid[idx] == FLOOR {
                    open += 1;
                }
            }
        }
        assert_eq!(regions, 1, "caves must stay connected");
        assert!(open > 48 * 48 / 5, "a share of the level must be open, got {open}");
        for x in 0..48 {
            assert_eq!(grid[x], FLOOR);
            assert_eq!(grid[47 * 48 + x], FLOOR);
        }
    }

    #[test]
    fn chebyshev_matches_dm_get_dist() {
        assert_eq!(chebyshev(0, 0, 3, 4), 4);
        assert_eq!(chebyshev(5, 5, 5, 5), 0);
        assert_eq!(chebyshev(10, 0, 0, 10), 10);
    }
}
