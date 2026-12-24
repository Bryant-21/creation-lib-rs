use super::*;

#[test]
fn a_flat_square_gets_a_two_unit_thick_hull() {
    let square = [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0], [0.0, 10.0, 0.0]];
    let (points, volume) = hull(&square);
    assert_eq!(points.len(), 8);
    assert!((volume - 200.0).abs() < 1e-6, "{volume}");
    let body = weigh(vec![points]);
    assert!(body.centre.iter().zip([5.0, 5.0, 0.0]).all(|(a, b)| (a - b).abs() < 1e-6), "{:?}", body.centre);
}
