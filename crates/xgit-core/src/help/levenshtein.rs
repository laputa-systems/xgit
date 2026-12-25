//! Weighted Damerau-Levenshtein distance, ported from upstream `levenshtein.c`.

pub(super) fn distance(string1: &[u8], string2: &[u8], w: i32, s: i32, a: i32, d: i32) -> i32 {
    let len2 = string2.len();
    let mut row0 = vec![0_i32; len2 + 1];
    let mut row1 = vec![0_i32; len2 + 1];
    let mut row2 = vec![0_i32; len2 + 1];
    for (j, cell) in row1.iter_mut().enumerate() {
        *cell = j as i32 * a;
    }
    for (i, &first) in string1.iter().enumerate() {
        row2[0] = (i as i32 + 1) * d;
        for j in 0..len2 {
            row2[j + 1] = row1[j] + s * i32::from(first != string2[j]);
            if i > 0
                && j > 0
                && string1[i - 1] == string2[j]
                && first == string2[j - 1]
                && row2[j + 1] > row0[j - 1] + w
            {
                row2[j + 1] = row0[j - 1] + w;
            }
            if row2[j + 1] > row1[j + 1] + d {
                row2[j + 1] = row1[j + 1] + d;
            }
            if row2[j + 1] > row2[j] + a {
                row2[j + 1] = row2[j] + a;
            }
        }
        std::mem::swap(&mut row0, &mut row1);
        std::mem::swap(&mut row1, &mut row2);
    }
    row1[len2]
}
