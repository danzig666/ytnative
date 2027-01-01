//! Old ARM glibc loaders (webOS 3.x) and the relocation-table layout lld writes.
//!
//! lld places `.ARM.exidx` between `.rel.dyn` (DT_REL) and `.rel.plt` (DT_JMPREL). With BIND_NOW
//! an old glibc loader treats both tables as one range from DT_REL to the end of DT_JMPREL, so it
//! reads the unwind table in the gap as relocations too and writes into read-only memory: the app
//! crashes before `main` (seen on an LG webOS 3.7 projector; PR #33 by chrisbrummel, who found it
//! and wrote the first, Python, version of this repair).
//! A library opened with RTLD_NOW hits the same: the text shaper crashed webOS 4.1 (glibc 2.19)
//! when the first card with such a title was drawn (#101).
//!
//! [`repair`] makes the two tables adjacent in the shipped (stripped) binary. Copies of both go
//! right after the zero-filled BSS of the last writable LOAD segment, which is extended to hold
//! them (the BSS becomes file-backed zeros); DT_REL / DT_JMPREL and the two section headers point
//! at the copies. The non-allocated file tail (section names, the section header table) moves
//! behind them. Code, data, symbol addresses, RELRO and stack flags are unchanged, so the debug
//! file still describes the shipped binary. A binary whose tables are already adjacent is returned
//! unchanged.

use anyhow::{bail, ensure, Context, Result};

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_W: u32 = 2;
const SHT_REL: u32 = 9;
const SHT_NOBITS: u32 = 8;
const SHF_ALLOC: u32 = 2;
const DT_NULL: u32 = 0;
const DT_PLTRELSZ: u32 = 2;
const DT_REL: u32 = 17;
const DT_RELSZ: u32 = 18;
const DT_RELENT: u32 = 19;
const DT_PLTREL: u32 = 20;
const DT_JMPREL: u32 = 23;

fn rd16(b: &[u8], o: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(b.get(o..o + 2).context("ELF truncated")?.try_into().unwrap()))
}
fn rd32(b: &[u8], o: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(b.get(o..o + 4).context("ELF truncated")?.try_into().unwrap()))
}
fn wr32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// A program header: where it is in the file, and its fields.
#[derive(Clone, Copy)]
struct Phdr {
    at: usize,
    typ: u32,
    offset: u32,
    vaddr: u32,
    filesz: u32,
    memsz: u32,
    flags: u32,
}

/// True when DT_REL + DT_RELSZ == DT_JMPREL (or there is nothing to merge).
pub fn adjacent(b: &[u8]) -> Result<bool> {
    let (_, tags) = dynamic(b, &phdrs(b)?)?;
    let get = |t: u32| tags.iter().find(|x| x.0 == t).map(|x| x.2);
    Ok(match (get(DT_REL), get(DT_RELSZ), get(DT_JMPREL)) {
        (Some(rel), Some(sz), Some(jmp)) => rel.wrapping_add(sz) == jmp,
        _ => true,
    })
}

fn phdrs(b: &[u8]) -> Result<Vec<Phdr>> {
    ensure!(b.get(..7) == Some(b"\x7fELF\x01\x01\x01".as_slice()), "not a 32-bit little-endian ELF");
    ensure!(rd16(b, 16)? == 3 && rd16(b, 18)? == 40, "not an ARM PIE (ET_DYN, EM_ARM)");
    let (po, pe, pn) = (rd32(b, 28)? as usize, rd16(b, 42)? as usize, rd16(b, 44)? as usize);
    ensure!(pe == 32 && rd16(b, 46)? == 40, "unexpected ELF header sizes");
    (0..pn)
        .map(|i| {
            let at = po + i * pe;
            let f = |k: usize| rd32(b, at + 4 * k);
            Ok(Phdr { at, typ: f(0)?, offset: f(1)?, vaddr: f(2)?, filesz: f(4)?, memsz: f(5)?, flags: f(6)? })
        })
        .collect()
}

/// The PT_DYNAMIC segment and its entries: (tag, file offset of the value, value).
fn dynamic(b: &[u8], ph: &[Phdr]) -> Result<(Phdr, Vec<(u32, usize, u32)>)> {
    let dy = *ph.iter().find(|p| p.typ == PT_DYNAMIC).context("no PT_DYNAMIC")?;
    let mut tags = Vec::new();
    for o in (dy.offset as usize..(dy.offset + dy.filesz) as usize).step_by(8) {
        let tag = rd32(b, o)?;
        if tag == DT_NULL {
            break;
        }
        tags.push((tag, o + 4, rd32(b, o + 4)?));
    }
    Ok((dy, tags))
}

/// The repaired binary (see the module docs); `raw` itself when nothing needs repairing.
pub fn repair(raw: &[u8]) -> Result<Vec<u8>> {
    let ph = phdrs(raw)?;
    let (dy, tags) = dynamic(raw, &ph)?;
    let tag = |t: u32| tags.iter().find(|x| x.0 == t).map(|x| (x.1, x.2)).with_context(|| format!("no dynamic tag {t}"));
    if tags.iter().all(|x| x.0 != DT_JMPREL) || tags.iter().all(|x| x.0 != DT_REL) {
        return Ok(raw.to_vec()); // one table or none: nothing to keep together
    }
    ensure!(tag(DT_RELENT)?.1 == 8 && tag(DT_PLTREL)?.1 == DT_REL, "expected REL relocations of 8 bytes");
    let ((rel_at, rel), (_, nrel)) = (tag(DT_REL)?, tag(DT_RELSZ)?);
    let ((jmp_at, jmp), (_, njmp)) = (tag(DT_JMPREL)?, tag(DT_PLTRELSZ)?);
    ensure!(nrel % 8 == 0 && njmp % 8 == 0 && njmp > 0, "odd relocation table sizes");
    if rel.wrapping_add(nrel) == jmp {
        return Ok(raw.to_vec());
    }

    let loads: Vec<Phdr> = ph.iter().copied().filter(|p| p.typ == PT_LOAD).collect();
    let last = *loads.iter().max_by_key(|p| p.vaddr).context("no PT_LOAD")?;
    ensure!(last.flags & PF_W != 0, "the last LOAD segment is not writable");
    let file_off = |va: u32, size: u32| -> Result<usize> {
        loads
            .iter()
            .find(|p| p.vaddr <= va && va as u64 + size as u64 <= p.vaddr as u64 + p.filesz as u64)
            .map(|p| (p.offset + (va - p.vaddr)) as usize)
            .context("a relocation table is not file-backed")
    };
    let (a, b) = (file_off(rel, nrel)?, file_off(jmp, njmp)?);
    let mut tables = raw[a..a + nrel as usize].to_vec();
    tables.extend_from_slice(&raw[b..b + njmp as usize]);

    // Everything after the last LOAD's file bytes is non-allocated metadata, moved behind the
    // copies.
    let old_end = last.offset + last.filesz;
    let shoff = rd32(raw, 32)?;
    ensure!(ph.iter().all(|p| p.filesz == 0 || p.offset + p.filesz <= old_end), "a segment lies in the file tail");
    ensure!(dy.offset + dy.filesz <= old_end && shoff >= old_end, "unexpected file layout");
    ensure!(raw.len() >= old_end as usize, "ELF truncated");
    let dest = (last.offset + last.memsz + 15) & !15;
    ensure!(dest - old_end < 1 << 20, "the BSS is too large to file-back");
    let end = dest + tables.len() as u32;
    let delta = end - old_end;

    let mut r = Vec::with_capacity(raw.len() + delta as usize);
    r.extend_from_slice(&raw[..old_end as usize]);
    r.resize(dest as usize, 0); // the BSS, as zeros in the file
    r.extend_from_slice(&tables);
    r.extend_from_slice(&raw[old_end as usize..]);

    let new_va = last.vaddr + (dest - last.offset);
    wr32(&mut r, last.at + 16, end - last.offset); // p_filesz
    wr32(&mut r, last.at + 20, end - last.offset); // p_memsz
    wr32(&mut r, 32, shoff + delta); // e_shoff
    wr32(&mut r, rel_at, new_va);
    wr32(&mut r, jmp_at, new_va + nrel);

    let sn = rd16(raw, 48)? as usize;
    for i in 0..sn {
        let o = (shoff + delta) as usize + i * 40;
        let (typ, flags, addr, offset, size) = (rd32(&r, o + 4)?, rd32(&r, o + 8)?, rd32(&r, o + 12)?, rd32(&r, o + 16)?, rd32(&r, o + 20)?);
        if typ != SHT_NOBITS && flags & SHF_ALLOC != 0 && offset >= old_end {
            bail!("an allocated section lies in the file tail");
        }
        if typ == SHT_REL && addr == rel {
            ensure!(size == nrel, ".rel.dyn size differs from DT_RELSZ");
            wr32(&mut r, o + 12, new_va);
            wr32(&mut r, o + 16, dest);
        } else if typ == SHT_REL && addr == jmp {
            ensure!(size == njmp, ".rel.plt size differs from DT_PLTRELSZ");
            wr32(&mut r, o + 12, new_va + nrel);
            wr32(&mut r, o + 16, dest + nrel);
        } else if typ != SHT_NOBITS && offset >= old_end {
            wr32(&mut r, o + 16, offset + delta);
        }
    }
    ensure!(adjacent(&r)?, "the repair left the tables apart");
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put32(r: &mut [u8], o: usize, v: &[u32]) {
        for (i, x) in v.iter().enumerate() {
            wr32(r, o + 4 * i, *x);
        }
    }

    /// A small ARM PIE: R LOAD, RW LOAD (dynamic + BSS), REL / unwind gap / JMPREL (PR #33's
    /// fixture).
    fn fixture() -> Vec<u8> {
        let mut r = vec![0u8; 0x680];
        r[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        let h: [u16; 2] = [3, 40];
        r[16..18].copy_from_slice(&h[0].to_le_bytes());
        r[18..20].copy_from_slice(&h[1].to_le_bytes());
        put32(&mut r, 20, &[1, 0x100, 52, 0x540, 0]);
        for (o, v) in [(40usize, 52u16), (42, 32), (44, 3), (46, 40), (48, 7), (50, 6)] {
            r[o..o + 2].copy_from_slice(&v.to_le_bytes());
        }
        put32(&mut r, 52, &[1, 0, 0, 0, 0x400, 0x400, 4, 0x1000]);
        put32(&mut r, 84, &[1, 0x400, 0x1400, 0x1400, 0x100, 0x180, 6, 0x1000]);
        put32(&mut r, 116, &[2, 0x400, 0x1400, 0x1400, 56, 56, 6, 4]);
        for (i, (t, v)) in [(17, 0x200), (18, 8), (19, 8), (23, 0x240), (2, 8), (20, 17), (0, 0)].into_iter().enumerate() {
            put32(&mut r, 0x400 + 8 * i, &[t, v]);
        }
        put32(&mut r, 0x200, &[0x1450, 23]);
        r[0x208..0x240].fill(b'E'); // the unwind table in the gap: never relocations
        put32(&mut r, 0x240, &[0x1454, 22]);
        let names = b"\0.rel.dyn\0.ARM.exidx\0.rel.plt\0.dynamic\0.bss\0.shstrtab\0";
        r[0x500..0x500 + names.len()].copy_from_slice(names);
        let sections: [[u32; 10]; 7] = [
            [0; 10],
            [1, 9, 2, 0x200, 0x200, 8, 0, 0, 4, 8],
            [10, 0x7000_0001, 2, 0x208, 0x208, 56, 0, 0, 4, 0],
            [21, 9, 2, 0x240, 0x240, 8, 0, 0, 4, 8],
            [30, 6, 3, 0x1400, 0x400, 56, 0, 0, 4, 8],
            [39, 8, 3, 0x1500, 0x500, 0x80, 0, 0, 4, 0],
            [44, 3, 0, 0, 0x500, names.len() as u32, 0, 0, 1, 0],
        ];
        for (i, s) in sections.iter().enumerate() {
            put32(&mut r, 0x540 + 40 * i, s);
        }
        r
    }

    fn sections(r: &[u8]) -> Vec<[u32; 10]> {
        let off = rd32(r, 32).unwrap() as usize;
        (0..7).map(|i| std::array::from_fn(|k| rd32(r, off + 40 * i + 4 * k).unwrap())).collect()
    }

    #[test]
    fn the_tables_become_adjacent_and_everything_else_is_kept() {
        let old = fixture();
        assert!(!adjacent(&old).unwrap());
        let new = repair(&old).unwrap();
        assert!(adjacent(&new).unwrap());
        assert_eq!(&new[0x500..0x580], &[0u8; 0x80][..], "the BSS stays zero");
        for (a, b) in sections(&old).iter().zip(sections(&new).iter()) {
            if a[1] != SHT_NOBITS && a[1] != 6 {
                // Section contents, the relocation tables included (at their new place).
                assert_eq!(old[a[4] as usize..(a[4] + a[5]) as usize], new[b[4] as usize..(b[4] + b[5]) as usize]);
            }
            if a[1] != SHT_REL {
                assert_eq!(a[3], b[3], "addresses are unchanged");
            }
        }
        assert_eq!(old[52 + 24..52 + 32], new[52 + 24..52 + 32], "R segment flags and alignment");
        assert_eq!(old[84 + 24..84 + 32], new[84 + 24..84 + 32], "RW segment flags and alignment");
    }

    #[test]
    fn a_repaired_binary_is_left_alone() {
        let once = repair(&fixture()).unwrap();
        assert_eq!(repair(&once).unwrap(), once);
    }

    #[test]
    fn other_binaries_are_refused() {
        let mut bad = fixture();
        bad[18..20].copy_from_slice(&62u16.to_le_bytes());
        assert!(repair(&bad).is_err(), "not ARM");
        let mut bad = fixture();
        wr32(&mut bad, 84 + 24, 4);
        assert!(repair(&bad).is_err(), "last LOAD not writable");
        assert!(repair(b"\x7fELF").is_err(), "truncated");
    }
}
