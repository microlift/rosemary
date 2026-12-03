/*-
 * Copyright (c) 1992, 1993
 *	The Regents of the University of California.  All rights reserved.
 *
 * This code is derived from software contributed to Berkeley by
 * Peter McIlroy.
 *
 * Redistribution and use in source and binary forms, with or without
 * modification, are permitted provided that the following conditions
 * are met:
 * 1. Redistributions of source code must retain the above copyright
 *    notice, this list of conditions and the following disclaimer.
 * 2. Redistributions in binary form must reproduce the above copyright
 *    notice, this list of conditions and the following disclaimer in the
 *    documentation and/or other materials provided with the distribution.
 * 4. Neither the name of the University nor the names of its contributors
 *    may be used to endorse or promote products derived from this software
 *    without specific prior written permission.
 *
 * THIS SOFTWARE IS PROVIDED BY THE REGENTS AND CONTRIBUTORS ``AS IS'' AND
 * ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
 * IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
 * ARE DISCLAIMED.  IN NO EVENT SHALL THE REGENTS OR CONTRIBUTORS BE LIABLE
 * FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
 * DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS
 * OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION)
 * HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
 * LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY
 * OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF
 * SUCH DAMAGE.
 */

// Rust translation of Apple Libc-1698.140.3, stdlib/FreeBSD/merge_b.c.
use std::ffi::{c_int, c_void};

const POINTER_SIZE: usize = size_of::<*mut u8>();
const NATURAL_THRESHOLD: usize = 16;
const EXPONENTIAL_THRESHOLD: usize = 6;

#[cfg(test)]
mod tests;

struct Buffer(*mut u8);

impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe { libc::free(self.0.cast()) };
    }
}

unsafe fn link(at: *mut u8) -> *mut *mut u8 {
    at.addr().next_multiple_of(POINTER_SIZE) as *mut *mut u8
}

unsafe fn insertion(
    base: *mut u8,
    count: usize,
    width: usize,
    compare: &mut impl FnMut(*const c_void, *const c_void) -> c_int,
) {
    // SAFETY: the caller owns count records and the comparator can read them.
    unsafe {
        for index in 1..count {
            let mut at = base.add(index * width);
            while at > base {
                let previous = at.sub(width);
                if compare(previous.cast(), at.cast()) <= 0 {
                    break;
                }
                std::ptr::swap_nonoverlapping(previous, at, width);
                at = previous;
            }
        }
    }
}

unsafe fn setup(
    base: *mut u8,
    scratch: *mut u8,
    count: usize,
    width: usize,
    compare: &mut impl FnMut(*const c_void, *const c_void) -> c_int,
) {
    // SAFETY: each run spans at least two records, which can hold its link.
    unsafe {
        if count <= 5 {
            insertion(base, count, width, compare);
            *link(scratch) = scratch.add(count * width);
            return;
        }
        let tail = 4 + (count & 1);
        let last = base.add((count - tail) * width);
        insertion(last, tail, width, compare);
        *link(scratch.add((count - tail) * width)) = scratch.add(count * width);
        let mut head = scratch;
        let mut first = base;
        let mut descending = compare(first.cast(), first.add(width).cast()) > 0;
        while first < last {
            let mut length = 2;
            let mut next = first.add(2 * width);
            while next < last {
                if (compare(next.cast(), next.add(width).cast()) > 0) != descending {
                    break;
                }
                length += 2;
                next = next.add(2 * width);
            }
            if length < NATURAL_THRESHOLD {
                loop {
                    let end = scratch.add(first.offset_from(base) as usize + 2 * width);
                    *link(head) = end;
                    head = end;
                    if descending {
                        std::ptr::swap_nonoverlapping(first, first.add(width), width);
                    }
                    first = first.add(2 * width);
                    if first >= next {
                        break;
                    }
                }
            } else {
                let run_end = next;
                next = first.add(2 * width);
                while next < run_end {
                    if (compare(next.sub(width).cast(), next.cast()) > 0) != descending {
                        let end = scratch.add(next.offset_from(base) as usize);
                        *link(head) = end;
                        head = end;
                        if descending {
                            reverse(first, next.sub(width), width);
                        }
                        first = next;
                    }
                    next = next.add(2 * width);
                }
                if descending {
                    reverse(first, next.sub(width), width);
                }
                first = next;
                let end = if next < last || compare(next.sub(width).cast(), next.cast()) > 0 {
                    scratch.add(next.offset_from(base) as usize)
                } else {
                    scratch.add(count * width)
                };
                *link(head) = end;
                head = end;
            }
            descending = !descending;
        }
    }
}

unsafe fn reverse(mut first: *mut u8, mut last: *mut u8, width: usize) {
    // SAFETY: the endpoints name distinct records of the same descending run.
    unsafe {
        while first < last {
            std::ptr::swap_nonoverlapping(first, last, width);
            first = first.add(width);
            last = last.sub(width);
        }
    }
}

unsafe fn boundary(
    key: *mut u8,
    mut first: *mut u8,
    mut end: *mut u8,
    width: usize,
    sense: c_int,
    big: &mut bool,
    compare: &mut impl FnMut(*const c_void, *const c_void) -> c_int,
) -> *mut u8 {
    // SAFETY: comparisons only dereference positions inside this live run.
    unsafe {
        if !*big {
            let mut passed = 0;
            loop {
                first = first.add(width);
                if first >= end || compare(key.cast(), first.cast()) <= sense {
                    return first;
                }
                passed += 1;
                if passed == EXPONENTIAL_THRESHOLD {
                    *big = true;
                    break;
                }
            }
        }
        let mut step = width;
        let fast = loop {
            let probe = first.wrapping_add(step);
            if probe >= end {
                let probe = end.sub(width);
                if probe > first && compare(key.cast(), probe.cast()) <= sense {
                    end = probe;
                } else {
                    first = probe;
                }
                break false;
            }
            if compare(key.cast(), probe.cast()) <= sense {
                end = probe;
                if step == width {
                    *big = false;
                }
                break true;
            }
            first = probe;
            step *= 2;
        };
        if fast {
            while step > width {
                step >>= 1;
                let probe = first.add(step);
                if compare(key.cast(), probe.cast()) <= sense {
                    end = probe;
                } else {
                    first = probe;
                }
            }
        } else {
            while end.offset_from(first) as usize > width {
                let step = ((end.offset_from(first) as usize / width) >> 1) * width;
                let probe = first.add(step);
                if compare(key.cast(), probe.cast()) <= sense {
                    end = probe;
                } else {
                    first = probe;
                }
            }
        }
        end
    }
}

pub(super) unsafe fn sort(
    base: *mut c_void,
    count: usize,
    width: usize,
    mut compare: impl FnMut(*const c_void, *const c_void) -> c_int,
) -> c_int {
    if width < POINTER_SIZE / 2 {
        crate::errno::set_guest(crate::errno::from_host(libc::EINVAL));
        return -1;
    }
    if count == 0 {
        return 0;
    }
    let Some(bytes) = count.checked_mul(width) else {
        crate::errno::set_guest(crate::errno::from_host(libc::ENOMEM));
        return -1;
    };
    let Some(allocation_size) = bytes.checked_add(POINTER_SIZE) else {
        crate::errno::set_guest(crate::errno::from_host(libc::ENOMEM));
        return -1;
    };
    // SAFETY: one scratch array, with room for the last aligned run link.
    let allocation = unsafe { libc::malloc(allocation_size) }.cast::<u8>();
    if allocation.is_null() {
        return -1;
    }
    let buffer = Buffer(allocation);
    // SAFETY: the caller owns count records; scratch has allocation_size bytes.
    unsafe {
        let base = base.cast::<u8>();
        let mut data = base;
        let mut runs = buffer.0;
        setup(data, runs, count, width, &mut compare);
        let mut big = false;
        while *link(runs) != runs.add(bytes) {
            let last = runs.add(bytes);
            let mut input = data;
            let mut output = runs;
            let mut next = runs;
            while next != last {
                let run_link = link(input);
                next = *link(next);
                let mut left = input;
                let mut right = data.add(next.offset_from(runs) as usize);
                let middle = right;
                if next != last {
                    next = *link(next);
                }
                input = data.add(next.offset_from(runs) as usize);
                while left < middle && right < input {
                    let from_left = compare(left.cast(), right.cast()) <= 0;
                    let (key, first, end, sense) = if from_left {
                        (right, left, middle, -1)
                    } else {
                        (left, right, input, 0)
                    };
                    let end = boundary(key, first, end, width, sense, &mut big, &mut compare);
                    let length = end.offset_from(first) as usize;
                    std::ptr::copy_nonoverlapping(first, output, length);
                    output = output.add(length);
                    std::ptr::copy_nonoverlapping(key, output, width);
                    output = output.add(width);
                    if from_left {
                        left = end;
                        right = right.add(width);
                    } else {
                        right = end;
                        left = left.add(width);
                    }
                }
                let (from, length) = if right < input {
                    (right, input.offset_from(right) as usize)
                } else {
                    (left, middle.offset_from(left) as usize)
                };
                if length != 0 {
                    std::ptr::copy_nonoverlapping(from, output, length);
                    output = output.add(length);
                }
                *run_link = input;
            }
            std::mem::swap(&mut data, &mut runs);
        }
        if runs == base {
            std::ptr::copy_nonoverlapping(data, base, bytes);
        }
    }
    0
}
