use bevy::prelude::*;

/// Marks entities that are rotated by `spin`.
#[derive(Component)]
struct Spin;

/// Opens a window with a spinning cube.
fn main() {
    App::new()
        .add_plugins(DefaultPlugins)
        .add_systems(Startup, setup)
        .add_systems(Update, spin)
        .run();
}

/// Spawns the cube, a light and the camera.
fn setup(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>
) {
    // spawn the cube
    commands.spawn((
        Mesh3d(meshes.add(Cuboid::default())),
        MeshMaterial3d(materials.add(Color::srgb(0.8, 0.2, 0.2))),
        Spin
    ));

    // spawn a light and a camera that looks at the cube
    commands.spawn((PointLight::default(), Transform::from_xyz(2.0, 4.0, 3.0)));
    commands.spawn((
        Camera3d::default(),
        Transform::from_xyz(0.0, 1.5, 4.0).looking_at(Vec3::ZERO, Vec3::Y)
    ));
}

/// Rotates every entity marked with `Spin`.
fn spin(time: Res<Time>, mut query: Query<&mut Transform, With<Spin>>) {
    for mut transform in &mut query {
        transform.rotate_y(time.delta_secs());
    }
}
