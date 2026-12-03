use super::*;

unsafe extern "C" fn integer(a: *const c_void, b: *const c_void) -> c_int {
    unsafe { (*a.cast::<i32>()).cmp(&*b.cast::<i32>()) as c_int }
}

#[test]
fn invalid_width_is_rejected_even_for_an_empty_array() {
    for width in 0..POINTER_SIZE / 2 {
        crate::errno::set_guest(73);
        assert_eq!(
            unsafe { super::super::mergesort(std::ptr::null_mut(), 0, width, None) },
            -1
        );
        assert_eq!(crate::errno::guest_errno(), libc::EINVAL);
    }
}

#[test]
fn empty_arrays_and_one_element_do_not_call_the_comparator() {
    unsafe {
        crate::errno::set_guest(73);
        assert_eq!(super::super::mergesort(std::ptr::null_mut(), 0, 4, None), 0);
        assert_eq!(crate::errno::guest_errno(), 73);
        let mut value = 42i32;
        assert_eq!(
            super::super::mergesort((&raw mut value).cast(), 1, 4, None),
            0
        );
        assert_eq!(value, 42);
        assert_eq!(
            super::super::mergesort_b((&raw mut value).cast(), 1, 4, std::ptr::null()),
            0
        );
        assert_eq!(value, 42);
    }
}

#[test]
fn equal_keys_keep_their_original_record_order() {
    let mut records: Vec<[i32; 2]> = (0..65).map(|i| [(i * 17) % 7, i]).collect();
    let mut expected = records.clone();
    expected.sort_by_key(|record| record[0]);
    assert_eq!(
        unsafe {
            super::super::mergesort(records.as_mut_ptr().cast(), records.len(), 8, Some(integer))
        },
        0
    );
    assert_eq!(records, expected);
}

#[test]
fn descending_natural_runs_remain_stable_at_duplicate_boundaries() {
    let mut records: Vec<[i32; 2]> = (0..100).map(|i| [(100 - i) / 3, i]).collect();
    let mut expected = records.clone();
    expected.sort_by_key(|record| record[0]);
    assert_eq!(
        unsafe {
            super::super::mergesort(records.as_mut_ptr().cast(), records.len(), 8, Some(integer))
        },
        0
    );
    assert_eq!(records, expected);
}

#[test]
fn unaligned_odd_width_records_preserve_their_guard_bytes() {
    let mut memory = [0xa5u8; 5 * 21 + 2];
    let mut expected = Vec::new();
    for i in 0..21 {
        let key = (i * 13) % 9;
        let mut record = [0; 5];
        record[..4].copy_from_slice(&(key as i32).to_ne_bytes());
        record[4] = i as u8;
        memory[1 + i * 5..1 + (i + 1) * 5].copy_from_slice(&record);
        expected.push(record);
    }
    expected.sort_by_key(|record| i32::from_ne_bytes(record[..4].try_into().unwrap()));
    unsafe {
        assert_eq!(
            sort(memory.as_mut_ptr().add(1).cast(), 21, 5, |a, b| {
                a.cast::<i32>()
                    .read_unaligned()
                    .cmp(&b.cast::<i32>().read_unaligned()) as c_int
            }),
            0
        );
    }
    assert_eq!(memory[0], 0xa5);
    assert_eq!(memory[memory.len() - 1], 0xa5);
    assert_eq!(&memory[1..memory.len() - 1], expected.as_flattened());
}

#[test]
fn a_comparator_can_sort_an_independent_array() {
    let mut values = [7i32, 3, 9, 1, 5, 2, 8, 4, 6];
    let mut calls = 0;
    unsafe {
        assert_eq!(
            sort(values.as_mut_ptr().cast(), values.len(), 4, |a, b| {
                calls += 1;
                let mut inner = [3i32, 1, 2];
                assert_eq!(
                    super::super::mergesort(inner.as_mut_ptr().cast(), 3, 4, Some(integer)),
                    0
                );
                assert_eq!(inner, [1, 2, 3]);
                integer(a, b)
            }),
            0
        );
    }
    assert!(calls > 0);
    assert_eq!(values, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
}
