//! Minimum-cost assignment for the range-diff cost matrix.
//!
//! Ported from upstream `linear-assignment.c`: Jonker & Volgenant's shortest
//! augmenting path algorithm for dense linear assignment.

/// The maximal cost in the cost matrix, upstream `COST_MAX`.
pub const COST_MAX: i64 = 1 << 16;

/// Computes a column-to-row and row-to-column assignment minimizing the total cost.
/// `cost` is indexed `[column + column_count * row]`.
pub fn compute_assignment(
    column_count: usize,
    row_count: usize,
    cost: &[i64],
    column2row: &mut [i32],
    row2column: &mut [i32],
) {
    if column_count < 2 {
        column2row[..column_count].fill(0);
        row2column[..row_count].fill(0);
        return;
    }
    let cost_at = |column: usize, row: usize| cost[column + column_count * row];
    column2row[..column_count].fill(-1);
    row2column[..row_count].fill(-1);
    let mut v = vec![0i64; column_count];

    for j in (0..column_count).rev() {
        let mut i1 = 0usize;
        for i in 1..row_count {
            if cost_at(j, i1) > cost_at(j, i) {
                i1 = i;
            }
        }
        v[j] = cost_at(j, i1);
        if row2column[i1] == -1 {
            row2column[i1] = j as i32;
            column2row[j] = i1 as i32;
        } else {
            if row2column[i1] >= 0 {
                row2column[i1] = -2 - row2column[i1];
            }
            column2row[j] = -1;
        }
    }

    let mut free_row = vec![0i32; row_count];
    let mut free_count = 0usize;
    for i in 0..row_count {
        let j1 = row2column[i];
        if j1 == -1 {
            free_row[free_count] = i as i32;
            free_count += 1;
        } else if j1 < -1 {
            row2column[i] = -2 - j1;
        } else {
            let j1 = j1 as usize;
            let start = if j1 == 0 { 1 } else { 0 };
            let mut min = cost_at(start, i) - v[start];
            for j in 1..column_count {
                if j != j1 {
                    let candidate = cost_at(j, i) - v[j];
                    if min > candidate {
                        min = candidate;
                    }
                }
            }
            v[j1] -= min;
        }
    }

    let empty_rows = if column_count < row_count { row_count - column_count } else { 0 };
    if free_count == empty_rows {
        return;
    }

    for _phase in 0..2 {
        let mut k = 0usize;
        let saved_free_count = free_count;
        free_count = 0;
        while k < saved_free_count {
            let i = free_row[k] as usize;
            k += 1;
            let mut j1 = 0usize;
            let mut u1 = cost_at(j1, i) - v[j1];
            let mut j2: i32 = -1;
            let mut u2 = i64::MAX;
            for j in 1..column_count {
                let c = cost_at(j, i) - v[j];
                if u2 > c {
                    if u1 < c {
                        u2 = c;
                        j2 = j as i32;
                    } else {
                        u2 = u1;
                        u1 = c;
                        j2 = j1 as i32;
                        j1 = j;
                    }
                }
            }
            if j2 < 0 {
                j2 = j1 as i32;
                u2 = u1;
            }
            let mut i0 = column2row[j1];
            if u1 < u2 {
                v[j1] -= u2 - u1;
            } else if i0 >= 0 {
                j1 = j2 as usize;
                i0 = column2row[j1];
            }
            if i0 >= 0 {
                if u1 < u2 {
                    k -= 1;
                    free_row[k] = i0;
                } else {
                    free_row[free_count] = i0;
                    free_count += 1;
                }
            }
            row2column[i] = j1 as i32;
            column2row[j1] = i as i32;
        }
    }

    let saved_free_count = free_count;
    let mut d = vec![0i64; column_count];
    let mut pred = vec![0i32; column_count];
    let mut col: Vec<i32> = (0..column_count as i32).collect();

    for free_index in 0..saved_free_count {
        let i1 = free_row[free_index] as usize;
        let mut low = 0usize;
        let mut up = 0usize;
        let mut j: i32 = -1;
        for jj in 0..column_count {
            d[jj] = cost_at(jj, i1) - v[jj];
            pred[jj] = i1 as i32;
            col[jj] = jj as i32;
        }
        let mut last: usize;
        let mut min: i64;
        'search: loop {
            last = low;
            min = d[col[up] as usize];
            up += 1;
            let mut k = up;
            while k < column_count {
                j = col[k];
                let jj = j as usize;
                let c = d[jj];
                if c <= min {
                    if c < min {
                        up = low;
                        min = c;
                    }
                    col[k] = col[up];
                    col[up] = j;
                    up += 1;
                }
                k += 1;
            }
            if (low..up).any(|k| column2row[col[k] as usize] == -1) {
                break 'search;
            }
            loop {
                let j1 = col[low] as usize;
                low += 1;
                let i = column2row[j1] as usize;
                let u1 = cost_at(j1, i) - v[j1] - min;
                let mut k = up;
                let mut reached_free = false;
                while k < column_count {
                    j = col[k];
                    let jj = j as usize;
                    let c = cost_at(jj, i) - v[jj] - u1;
                    if c < d[jj] {
                        d[jj] = c;
                        pred[jj] = i as i32;
                        if c == min {
                            if column2row[jj] == -1 {
                                reached_free = true;
                                break;
                            }
                            col[k] = col[up];
                            col[up] = jj as i32;
                            up += 1;
                        }
                    }
                    k += 1;
                }
                if reached_free {
                    break 'search;
                }
                if low == up {
                    break;
                }
            }
        }

        for k in 0..last {
            let j1 = col[k] as usize;
            v[j1] += d[j1] - min;
        }
        loop {
            if j < 0 {
                break;
            }
            let i = pred[j as usize];
            column2row[j as usize] = i;
            let previous = row2column[i as usize];
            row2column[i as usize] = j;
            j = previous;
            if i1 == i as usize {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_column_is_zeroed() {
        let mut c2r = vec![-1; 1];
        let mut r2c = vec![-1; 1];
        compute_assignment(1, 1, &[5], &mut c2r, &mut r2c);
        assert_eq!(c2r, vec![0]);
        assert_eq!(r2c, vec![0]);
    }

    #[test]
    fn assignment_minimizes_total_cost() {
        let cost = vec![
            4, 1, 3, // column 0..2 for row 0
            2, 0, 5, // row 1
            3, 2, 2, // row 2
        ];
        let mut c2r = vec![-1; 3];
        let mut r2c = vec![-1; 3];
        compute_assignment(3, 3, &cost, &mut c2r, &mut r2c);
        assert_eq!(c2r, vec![1, 0, 2]);
        assert_eq!(r2c, vec![1, 0, 2]);
        let total: i64 = (0..3).map(|col| cost[col + 3 * c2r[col] as usize]).sum();
        assert_eq!(total, 1 + 2 + 2);
    }
}
