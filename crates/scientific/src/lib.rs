use scirs2_core::ndarray::{Array1, Array2, Array3, Ix3};
use scirs2_interpolate::interp1d::pchip::PchipInterpolator;
use scirs2_interpolate::interp1d::{ExtrapolateMode, Interp1d, InterpolationMethod};
use scirs2_ndimage::filters::{BorderMode, gaussian_filter, median_filter};
use scirs2_ndimage::morphology::{Connectivity, distance_transform_edt, find_objects_2d, label_2d};
use scirs2_signal::filter::{FilterType, butter, lfilter};
use scirs2_spatial::KDTree;

fn err(err: impl std::fmt::Display) -> String {
    err.to_string()
}

pub fn kdtree_query(
    points: &Array2<f64>,
    queries: &Array2<f64>,
    k: usize,
) -> Result<(Array2<f64>, Array2<usize>), String> {
    if points.nrows() == 0 {
        return Err("KDTree input has no points".into());
    }
    if k == 0 {
        return Err("k must be at least 1".into());
    }
    if points.ncols() != queries.ncols() {
        return Err(format!(
            "query dimension {} does not match point dimension {}",
            queries.ncols(),
            points.ncols()
        ));
    }

    let nearest_count = k.min(points.nrows());
    let tree = KDTree::new(points).map_err(err)?;
    let mut distances = Array2::<f64>::zeros((queries.nrows(), nearest_count));
    let mut indices = Array2::<usize>::zeros((queries.nrows(), nearest_count));

    for (row_index, query) in queries.outer_iter().enumerate() {
        let query_vec: Vec<f64> = query.iter().copied().collect();
        let (query_indices, query_distances) = tree.query(&query_vec, nearest_count).map_err(err)?;
        for neighbor_index in 0..nearest_count {
            indices[[row_index, neighbor_index]] = query_indices[neighbor_index];
            distances[[row_index, neighbor_index]] = query_distances[neighbor_index];
        }
    }
    Ok((distances, indices))
}

pub fn butter_lfilter(
    data: &[f64],
    normal_cutoff: f64,
    filter_type: &str,
    order: usize,
) -> Result<Vec<f64>, String> {
    let filter_type = match filter_type {
        "high" | "highpass" => FilterType::Highpass,
        "low" | "lowpass" => FilterType::Lowpass,
        other => return Err(format!("unsupported filter type: {other}")),
    };
    let (b, a) = butter(order, normal_cutoff, filter_type).map_err(err)?;
    lfilter(&b, &a, data).map_err(err)
}

pub fn distance_transform_indices_2d(input: &Array2<bool>) -> Result<Array3<i32>, String> {
    let input = input.clone().into_dyn();
    let (_, indices) = distance_transform_edt(&input, None, false, true).map_err(err)?;
    let indices = indices.ok_or_else(|| "missing EDT indices".to_string())?;
    indices.into_dimensionality::<Ix3>().map_err(err)
}

pub fn label_2d_native(input: &Array2<bool>) -> Result<(Array2<usize>, usize), String> {
    label_2d(input, Some(Connectivity::Face)).map_err(err)
}

pub fn find_objects_2d_native(
    labels: &Array2<usize>,
) -> Result<Vec<(usize, usize, usize, usize, usize)>, String> {
    let objects = find_objects_2d(labels).map_err(err)?;
    Ok(objects
        .into_iter()
        .map(|bbox| {
            (
                bbox.label,
                bbox.min_row,
                bbox.max_row,
                bbox.min_col,
                bbox.max_col,
            )
        })
        .collect())
}

pub fn gaussian_filter1d(data: &[f64], sigma: f64) -> Result<Vec<f64>, String> {
    let input = Array1::from_iter(data.iter().copied());
    let output = gaussian_filter(&input, sigma, Some(BorderMode::Nearest), None).map_err(err)?;
    Ok(output.iter().copied().collect())
}

pub fn median_filter1d(data: &[f64], size: usize) -> Result<Vec<f64>, String> {
    if size == 0 {
        return Err("median filter size must be positive".into());
    }
    let input = Array1::from_iter(data.iter().copied());
    let output = median_filter(&input, &[size], Some(BorderMode::Nearest)).map_err(err)?;
    Ok(output.iter().copied().collect())
}

pub fn pchip_interpolate(x: &[f64], y: &[f64], xi: &[f64]) -> Result<Vec<f64>, String> {
    let x = Array1::from_iter(x.iter().copied());
    let y = Array1::from_iter(y.iter().copied());
    let xi = Array1::from_iter(xi.iter().copied());
    let interpolator = PchipInterpolator::new(&x.view(), &y.view(), true).map_err(err)?;
    let output = interpolator.evaluate_array(&xi.view()).map_err(err)?;
    Ok(output.iter().copied().collect())
}

pub fn cubic_interpolate(x: &[f64], y: &[f64], xi: &[f64]) -> Result<Vec<f64>, String> {
    let x = Array1::from_iter(x.iter().copied());
    let y = Array1::from_iter(y.iter().copied());
    let xi = Array1::from_iter(xi.iter().copied());
    let interpolator = Interp1d::new(
        &x.view(),
        &y.view(),
        InterpolationMethod::Cubic,
        ExtrapolateMode::Extrapolate,
    )
    .map_err(err)?;
    let output = interpolator.evaluate_array(&xi.view()).map_err(err)?;
    Ok(output.iter().copied().collect())
}
