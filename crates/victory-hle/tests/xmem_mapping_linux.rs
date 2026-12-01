#![cfg(target_os = "linux")]

use std::ptr::null_mut;
use std::time::Instant;

use victory_hle::modules::xmem_linux::{
    XMemAllocatePhysicalPages, XMemFreePhysicalPages, XMemMapPhysicalPages,
    XMemMapPhysicalPagesScatter, XMemVirtualAlloc, title_virtual_free,
};

const PAGE_SIZE: usize = 64 * 1024;
const LARGE_PAGE_COUNT: usize = 99_776;

#[test]
fn large_contiguous_physical_mapping_uses_a_sparse_virtual_range() {
    let len = LARGE_PAGE_COUNT * PAGE_SIZE;
    let base = XMemVirtualAlloc(null_mut(), len, 0x2000, 0x04, 0);
    assert!(!base.is_null());

    let mut count = LARGE_PAGE_COUNT;
    let mut pages = vec![0; count];
    assert_eq!(
        XMemAllocatePhysicalPages(0, &mut count, pages.as_mut_ptr()),
        1
    );
    assert_eq!(count, LARGE_PAGE_COUNT);

    let scatter_base = XMemVirtualAlloc(null_mut(), len, 0x2000, 0x04, 0);
    assert!(!scatter_base.is_null());
    let addresses: Vec<_> = (0..count)
        .map(|i| scatter_base.wrapping_byte_add(i * PAGE_SIZE))
        .collect();

    let started = Instant::now();
    assert_eq!(XMemMapPhysicalPages(base, count, pages.as_ptr()), base);
    let contiguous_elapsed = started.elapsed();

    let started = Instant::now();
    assert_eq!(
        XMemMapPhysicalPagesScatter(addresses.as_ptr(), count, pages.as_ptr()),
        1
    );
    let scatter_elapsed = started.elapsed();
    println!(
        "mapped {count} 64KiB pages ({len:#x} bytes): contiguous={contiguous_elapsed:?}, scatter={scatter_elapsed:?}"
    );

    unsafe {
        base.cast::<u8>().write(0x5a);
        base.byte_add(len - PAGE_SIZE).cast::<u8>().write(0xa5);
        assert_eq!(scatter_base.cast::<u8>().read(), 0x5a);
        scatter_base
            .byte_add(len - PAGE_SIZE)
            .cast::<u8>()
            .write(0x7f);
        assert_eq!(base.byte_add(len - PAGE_SIZE).cast::<u8>().read(), 0x7f);
    }

    assert_eq!(title_virtual_free(base, len, 0x8000), 1);
    assert_eq!(title_virtual_free(scatter_base, len, 0x8000), 1);
    assert_eq!(XMemFreePhysicalPages(count, pages.as_ptr()), 1);
}

#[test]
fn preserve_placeholder_keeps_the_range_reserved_and_inaccessible() {
    let len = 3 * PAGE_SIZE;
    let base = XMemVirtualAlloc(null_mut(), len, 0x2000, 0x01, 0);
    assert!(!base.is_null());

    let middle = base.wrapping_byte_add(PAGE_SIZE);
    assert_eq!(title_virtual_free(middle.cast(), PAGE_SIZE, 0x8002), 1);

    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let address = middle as usize;
    let mapping = maps
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let (start, end) = fields.next()?.split_once('-')?;
            let start = usize::from_str_radix(start, 16).ok()?;
            let end = usize::from_str_radix(end, 16).ok()?;
            (start <= address && address < end).then(|| fields.next().unwrap_or(""))
        })
        .expect("preserved placeholder remains mapped");
    assert_eq!(mapping, "---p");

    assert_eq!(title_virtual_free(base, len, 0x8000), 1);
}
