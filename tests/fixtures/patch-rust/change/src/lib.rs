pub fn value() -> i32 { let v = [1, 2]; *v.iter().filter(|x| **x > 0).next().unwrap() }
