use rolldown_utils::rayon::{IntoParallelIterator, ParallelIterator};

/// Strings shorter than this are copied on the calling thread.
const MIN_PARALLEL_BYTES: usize = 512 * 1024;

/// `parts.concat()`. For a long string, the copies and the page faults of the new allocation are
/// spread over the rayon pool.
pub fn concat_strings(parts: &[&str]) -> String {
  let len = parts.iter().map(|part| part.len()).sum::<usize>();
  if len < MIN_PARALLEL_BYTES {
    return parts.concat();
  }
  let mut out = Vec::<u8>::with_capacity(len);
  let mut spare = &mut out.spare_capacity_mut()[..len];
  let mut jobs = Vec::with_capacity(parts.len());
  for part in parts {
    let (slot, rest) = spare.split_at_mut(part.len());
    spare = rest;
    jobs.push((part.as_bytes(), slot));
  }
  jobs.into_par_iter().for_each(|(part, slot)| {
    slot.write_copy_of_slice(part);
  });
  // SAFETY: The slots cover the first `len` bytes, and each is filled with valid UTF-8 above.
  unsafe {
    out.set_len(len);
    String::from_utf8_unchecked(out)
  }
}
