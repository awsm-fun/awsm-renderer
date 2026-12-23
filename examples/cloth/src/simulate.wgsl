// A sheet of COLUMNS x ROWS points held by its top edge. `step` advances it by
// one short time step; `publish` writes what the vertex hook reads.
//
// The constants COLUMNS, ROWS, SPACING, TOP and STEP come from simulation.rs.

struct Point {
    position: vec3<f32>,
    // Simulated seconds, the same in every point: it moves the rail and the
    // wind, and stands still while the simulation does.
    time: f32,
    velocity: vec3<f32>,
}

@group(0) @binding(0) var<storage, read> before: array<Point>;
@group(0) @binding(1) var<storage, read_write> after: array<Point>;

fn index(c: vec2<i32>) -> u32 {
    return u32(c.y * COLUMNS + c.x);
}

fn inside(c: vec2<i32>) -> bool {
    return all(c >= vec2<i32>(0)) && c.x < COLUMNS && c.y < ROWS;
}

fn rest(c: vec2<i32>) -> vec3<f32> {
    return vec3<f32>(
        (f32(c.x) - f32(COLUMNS - 1) * 0.5) * SPACING,
        TOP - f32(c.y) * SPACING,
        0.0,
    );
}

// Every sixth point of the top row hangs on the rail.
fn on_rail(c: vec2<i32>) -> bool {
    return c.y == 0 && c.x % 6 == 0;
}

// The rail slides sideways, and the rings sit closer than the cloth is wide.
fn rail(c: vec2<i32>, t: f32) -> vec3<f32> {
    return rest(c) * vec3<f32>(0.85, 1.0, 1.0) + vec3<f32>(0.45 * sin(t * 1.7), 0.0, 0.0);
}

fn normal_of(c: vec2<i32>) -> vec3<f32> {
    let low = vec2<i32>(0);
    let high = vec2<i32>(COLUMNS - 1, ROWS - 1);
    let left = before[index(clamp(c - vec2<i32>(1, 0), low, high))].position;
    let right = before[index(clamp(c + vec2<i32>(1, 0), low, high))].position;
    let up = before[index(clamp(c - vec2<i32>(0, 1), low, high))].position;
    let down = before[index(clamp(c + vec2<i32>(0, 1), low, high))].position;
    let n = cross(right - left, up - down);
    return n / max(length(n), 1e-9);
}

// Where a point goes if nothing holds it.
fn predicted(c: vec2<i32>, t: f32) -> vec3<f32> {
    if (on_rail(c)) {
        return rail(c, t);
    }
    let p = before[index(c)];
    return p.position + p.velocity * STEP;
}

@compute @workgroup_size(8, 8)
fn step_cloth(@builtin(global_invocation_id) id: vec3<u32>) {
    let c = vec2<i32>(id.xy);
    if (!inside(c)) {
        return;
    }
    let i = index(c);
    let now = before[i];
    let t = now.time;
    var next = predicted(c, t + STEP);

    if (!on_rail(c)) {
        // Pull towards the rest distance to the neighbours: along the threads,
        // across them, and two apart against folding.
        var offsets = array<vec3<i32>, 6>(
            vec3<i32>(1, 0, 1), vec3<i32>(0, 1, 1),
            vec3<i32>(1, 1, 1), vec3<i32>(1, -1, 1),
            vec3<i32>(2, 0, 0), vec3<i32>(0, 2, 0),
        );
        var pull = vec3<f32>(0.0);
        for (var k = 0; k < 12; k++) {
            let o = offsets[k / 2] * vec3<i32>(vec2<i32>(1 - 2 * (k % 2)), 1);
            let other = c + o.xy;
            if (!inside(other)) {
                continue;
            }
            let d = predicted(other, t + STEP) - next;
            let distance = max(length(d), 1e-6);
            let wanted = length(vec2<f32>(o.xy)) * SPACING;
            let share = select(0.5, 1.0, on_rail(other));
            let strength = select(0.05, 0.35, o.z == 1);
            pull += d / distance * (distance - wanted) * share * strength;
        }
        next += pull;
    }

    var velocity = (next - now.position) / STEP;
    if (!on_rail(c)) {
        // Air pushes on the sheet along its normal, by the speed relative to
        // a wind that comes and goes.
        let n = normal_of(c);
        let gust = 1.0 + sin(t * 0.9) + 0.4 * sin(t * 2.3 + now.position.x * 2.0);
        let wind = vec3<f32>(0.3, 0.0, 1.1) * gust;
        velocity += n * dot(wind - velocity, n) * 2.5 * STEP;
        velocity.y -= 9.8 * STEP;
        velocity *= 1.0 - 0.3 * STEP;
    }
    after[i] = Point(next, t + STEP, velocity);
}

@compute @workgroup_size(8, 8)
fn reset(@builtin(global_invocation_id) id: vec3<u32>) {
    let c = vec2<i32>(id.xy);
    if (inside(c)) {
        after[index(c)] = Point(rail(c, 0.0), 0.0, vec3<f32>(0.0));
    }
}

// The slice of the renderer's buffer: a position per point, then a normal per
// point, both vec4.
@group(0) @binding(2) var<storage, read_write> drawn: array<vec4<f32>>;

@compute @workgroup_size(8, 8)
fn publish(@builtin(global_invocation_id) id: vec3<u32>) {
    let c = vec2<i32>(id.xy);
    if (inside(c)) {
        let i = index(c);
        drawn[i] = vec4<f32>(before[i].position, 0.0);
        drawn[i + u32(COLUMNS * ROWS)] = vec4<f32>(normal_of(c), 0.0);
    }
}
