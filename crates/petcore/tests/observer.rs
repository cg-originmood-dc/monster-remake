//! 魔物觀測者 v3.12 的輸入與輸出。測試資料獨立於 Rust 正推公式。
use petcore::{custom::NullStore, Engine};
use serde_json::{json, Value};

const GROW: [i32; 5] = [18, 8, 20, 34, 45];

fn guess(g: [i32; 5], lvl: i32, s: [i32; 5], mode: &str) -> Value {
    Engine::new(Box::new(NullStore))
        .dispatch(
            "guess",
            json!({"req":{
                "grow":{"hp":g[0],"atk":g[1],"def":g[2],"agi":g[3],"mp":g[4],"bprate":0.2},
                "target":{"lvl":lvl,"hp":s[0],"mp":s[1],"atk":s[2],"def":s[3],"agi":s[4]},
                "calc_mode":mode,"mode":"observer"
            }}),
        )
        .unwrap()
}

// 每行依次是案例、五軸實檔、五軸隨機檔、五軸手動點。前端另按機率排序，
// 所以只比較內容和每列出現次數。
fn compare_rows(case: &str, result: &Value) {
    let mut expected: Vec<Vec<i64>> = include_str!("v312.txt")
        .lines()
        .filter_map(|line| {
            let (name, data) = line.split_once(' ').unwrap();
            (name == case).then(|| {
                data.split_whitespace()
                    .map(|v| v.parse().unwrap())
                    .collect()
            })
        })
        .collect();
    let mut actual: Vec<Vec<i64>> = result["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            ["grow", "random", "manual"]
                .into_iter()
                .flat_map(|key| row[key].as_array().unwrap())
                .map(|v| v.as_i64().unwrap())
                .collect()
        })
        .collect();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "{case}");
}

#[test]
fn smart_allocation_stops_at_first_feasible_width() {
    for (s, width, count) in [
        ([1098, 1711, 156, 269, 263], 0, 8),
        ([1167, 2401, 169, 283, 270], 1, 6),
        ([1440, 1815, 257, 286, 274], 2, 9),
        ([1385, 1829, 222, 366, 275], 3, 65),
        ([1385, 1829, 222, 339, 293], 4, 150),
        ([1345, 1914, 210, 328, 300], 5, 152),
    ] {
        let r = guess(GROW, 70, s, "smart");
        assert_eq!(r["total"], count);
        compare_rows(&format!("smart{width}"), &r);
        for c in r["candidates"].as_array().unwrap() {
            assert_eq!(
                c["manual"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|v| v.as_i64().unwrap() > 0)
                    .count(),
                width
            );
        }
    }
}

#[test]
fn single_axes_and_wrapped_growth() {
    for (mode, s, count) in [
        ("hp", [1650, 1780, 169, 283, 270], 6),
        ("atk", [1236, 1849, 342, 290, 277], 3),
        ("def", [1305, 1849, 176, 476, 277], 5),
        ("agi", [1305, 1849, 176, 290, 401], 6),
        ("mp", [1167, 2401, 169, 283, 270], 6),
    ] {
        let r = guess(GROW, 70, s, mode);
        assert_eq!(r["total"], count);
        compare_rows(mode, &r);
    }
    let r = guess([69, 8, 20, 34, 45], 70, [876, 1683, 150, 263, 261], "none");
    assert_eq!(r["total"], 4);
    compare_rows("none", &r);
    for c in r["candidates"].as_array().unwrap() {
        assert_eq!(c["lost"], json!([1, 2, 1, 0, 4]));
    }
}

#[test]
fn wild_apparent_tiers_and_marginals() {
    for (s, class) in [
        ([1282, 1933, 188, 312, 297], 0),
        ([1203, 1813, 178, 294, 280], 3),
        ([1150, 1733, 171, 282, 268], 5),
    ] {
        let r = guess(GROW, 70, s, "wild");
        let d = &r["distribution"];
        let a = &d["apparent_combos"];
        assert_eq!(a.as_array().unwrap().len(), 1);
        assert_eq!(a[0]["class"], class);
        assert_eq!(a[0]["apparent"], json!([1, 0, 1, 2, -2]));
        assert_eq!(r["total"], 155);
        for (p, expected) in d["lost_marginal"][0]
            .as_array()
            .unwrap()
            .iter()
            .zip([32, 36, 22, 8, 2])
        {
            assert_eq!(p.as_f64().unwrap().round() as i32, expected);
        }
    }
}

#[test]
fn candidate_weights_and_corrections() {
    let scorpion = guess([34, 43, 22, 20, 6], 71, [1570, 934, 615, 307, 190], "smart");
    let dragon = guess([32, 37, 37, 12, 7], 26, [618, 348, 171, 186, 73], "smart");
    let duck = guess([40, 45, 10, 20, 10], 17, [481, 291, 182, 71, 68], "smart");
    for (r, expected) in [
        (
            scorpion,
            vec![([5, 1, 2, 2, 0], 6000, true), ([5, 1, 3, 1, 0], 4000, true)],
        ),
        (
            dragon,
            vec![
                ([3, 4, 1, 2, 0], 4082, false),
                ([4, 4, 1, 1, 0], 2041, true),
                ([3, 5, 1, 1, 0], 1633, false),
                ([4, 4, 0, 2, 0], 1020, true),
                ([3, 5, 0, 2, 0], 816, false),
                ([4, 5, 0, 1, 0], 408, true),
            ],
        ),
        (
            duck,
            vec![
                ([2, 2, 2, 2, 2], 6000, false),
                ([2, 1, 2, 3, 2], 4000, false),
            ],
        ),
    ] {
        let rows = r["candidates"].as_array().unwrap();
        assert_eq!(rows.len(), expected.len());
        for (c, (random, basis_points, adjusted)) in rows.iter().zip(expected) {
            assert_eq!(c["random"], json!(random));
            assert_eq!(
                (c["percent"].as_f64().unwrap() * 100.).round() as i32,
                basis_points
            );
            assert_eq!(c["approximate"], adjusted);
        }
    }
}

// 延伸測試。沿用第 3 系入手樣本，手算兩級成長和兩點力量。
#[test]
fn both_observations_must_share_the_same_wild_origin() {
    let mut engine = Engine::new(Box::new(NullStore));
    let mut input = json!({"req":{
        "grow":{"hp":18,"atk":8,"def":20,"agi":34,"mp":45,"bprate":0.2},
        "target":{"lvl":72,"hp":1236,"mp":1863,"atk":187,"def":301,"agi":287},
        "calc_mode":"wild","mode":"observer","not_order_point":69,
        "catch_stat":{"lvl":70,"hp":1203,"mp":1813,"atk":178,"def":294,"agi":280}
    }});
    let r = engine.dispatch("guess", input.clone()).unwrap();
    assert_eq!(r["point"], 2);
    assert!(r["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["class"] == 3
            && c["grow"] == json!([17, 6, 19, 34, 41])
            && c["random"] == json!([2, 2, 2, 2, 2])
            && c["manual"] == json!([0, 2, 0, 0, 0])));
    input["req"]["catch_stat"]["hp"] = json!(1282);
    assert_eq!(engine.dispatch("guess", input).unwrap()["total"], 0);
}
