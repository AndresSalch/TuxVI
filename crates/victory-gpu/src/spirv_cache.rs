use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use victory_pipeline::{Cache, Converter};
use victory_shader::emit::spirv::{SpirvDescriptor, SpirvDescriptorKind, SpirvShader};
use victory_shader::{HwStage, resource::Role};

const FORMAT: u32 = 9;
const MAGIC: &[u8; 4] = b"VSP1";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

static CACHE: OnceLock<Cache> = OnceLock::new();

/// Keeps translated SPIR-V modules in `dir` across runs.
pub fn use_spirv_cache(dir: PathBuf) {
    match Cache::open(dir) {
        Ok(cache) => {
            if CACHE.set(cache).is_err() {
                tracing::warn!("SPIR-V cache was already configured");
            }
        }
        Err(error) => tracing::warn!(error = %error, "no SPIR-V cache"),
    }
}

pub(crate) fn spirv_shader(container: &[u8]) -> Result<SpirvShader, String> {
    let translate = |bytes: &[u8]| {
        victory_shader::emit::spirv::translate_spirv(bytes).map_err(|error| error.to_string())
    };
    match CACHE.get() {
        Some(cache) => cached(cache, &build(), container, translate),
        None => translate(container),
    }
}

pub fn precompile(container: &[u8]) -> Result<bool, String> {
    let before = CACHE_HITS.load(Ordering::Relaxed);
    let translate = |bytes: &[u8]| {
        victory_shader::emit::spirv::translate_spirv(bytes).map_err(|error| error.to_string())
    };
    match CACHE.get() {
        Some(cache) => {
            cached(cache, &build(), container, translate)?;
        }
        None => {
            translate(container)?;
        }
    }
    Ok(CACHE_HITS.load(Ordering::Relaxed) != before)
}

static CACHE_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn build() -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"victory-gpu SPIR-V translation");
    hash.update(&victory_shader::TRANSLATOR_VERSION.to_le_bytes());
    hash.update(&victory_shader::emit::translation_settings_fingerprint());
    *hash.finalize().as_bytes()
}

struct Translate<F> {
    translate: F,
    version: u32,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<SpirvShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        "shader.spirv"
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(input.len() >= 32, "SPIR-V cache key is truncated");
        self.ran.store(true, Ordering::Relaxed);
        let shader = (self.translate)(&input[32..]).map_err(anyhow::Error::msg)?;
        Ok(encode(&shader))
    }
}

fn cached(
    cache: &Cache,
    build: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<SpirvShader, String> + Send + Sync,
) -> Result<SpirvShader, String> {
    let input = [&build[..], container].concat();
    let converter = Translate {
        translate,
        version: FORMAT,
        ran: AtomicBool::new(false),
    };
    for _ in 0..3 {
        let path = cache
            .get_or_convert(&converter, &input)
            .map_err(|error| format!("{error:#}"))?;
        if let Some(shader) = std::fs::read(&path).ok().and_then(|bytes| decode(&bytes)) {
            if !converter.ran.load(Ordering::Relaxed) {
                CACHE_HITS.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(shader);
        }
        tracing::debug!(path = %path.display(), "unreadable SPIR-V cache entry; translating again");
        let _ = std::fs::remove_file(path);
    }
    (converter.translate)(container)
}

fn encode(shader: &SpirvShader) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, value: u32| out.extend_from_slice(&value.to_le_bytes());
    let stage = STAGES
        .iter()
        .position(|&stage| stage == shader.stage)
        .expect("SPIR-V stage is a known hardware stage") as u32;
    for value in [
        stage,
        shader.storage_buffers,
        shader.group_size.0,
        shader.group_size.1,
        shader.group_size.2,
        shader.words.len() as u32,
    ] {
        word(&mut out, value);
    }
    for &instruction in &shader.words {
        word(&mut out, instruction);
    }
    word(&mut out, shader.descriptors.len() as u32);
    for descriptor in &shader.descriptors {
        out.extend_from_slice(&(descriptor.site.0 as u64).to_le_bytes());
        out.extend_from_slice(&(descriptor.site.1 as u64).to_le_bytes());
        let role = match descriptor.role {
            Role::Resource => 0,
            Role::Sampler => 1,
        };
        let kind = match descriptor.kind {
            SpirvDescriptorKind::UniformBuffer => 0,
            SpirvDescriptorKind::StorageBuffer => 1,
            SpirvDescriptorKind::SampledImage2d => 2,
            SpirvDescriptorKind::SampledImage3d => 3,
            SpirvDescriptorKind::SampledImageCube => 4,
            SpirvDescriptorKind::SampledImage2dArray => 5,
            SpirvDescriptorKind::StorageImage2d => 6,
            SpirvDescriptorKind::Sampler => 7,
            SpirvDescriptorKind::StorageImage1d => 8,
            SpirvDescriptorKind::StorageImage3d => 9,
            SpirvDescriptorKind::StorageImage1dArray => 10,
            SpirvDescriptorKind::StorageImage2dArray => 11,
        };
        for value in [
            role,
            u32::from(descriptor.static_sampler),
            descriptor.set,
            descriptor.binding,
            kind,
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, shader.fallback_instructions.len() as u32);
    for fallback in &shader.fallback_instructions {
        word(&mut out, fallback.len() as u32);
        out.extend_from_slice(fallback.as_bytes());
    }
    out
}

fn decode(bytes: &[u8]) -> Option<SpirvShader> {
    struct Reader<'a> {
        bytes: &'a [u8],
        offset: usize,
    }
    impl Reader<'_> {
        fn word(&mut self) -> Option<u32> {
            let end = self.offset.checked_add(4)?;
            let value = u32::from_le_bytes(self.bytes.get(self.offset..end)?.try_into().ok()?);
            self.offset = end;
            Some(value)
        }
        fn u64(&mut self) -> Option<u64> {
            let end = self.offset.checked_add(8)?;
            let value = u64::from_le_bytes(self.bytes.get(self.offset..end)?.try_into().ok()?);
            self.offset = end;
            Some(value)
        }
    }
    if bytes.get(..4)? != MAGIC {
        return None;
    }
    let mut reader = Reader { bytes, offset: 4 };
    let stage = *STAGES.get(reader.word()? as usize)?;
    let storage_buffers = reader.word()?;
    let group_size = (reader.word()?, reader.word()?, reader.word()?);
    let word_count = reader.word()? as usize;
    if word_count < 5 || word_count > reader.bytes.len().saturating_sub(reader.offset) / 4 {
        return None;
    }
    let mut words = Vec::with_capacity(word_count);
    for _ in 0..word_count {
        words.push(reader.word()?);
    }
    if words.first().copied() != Some(0x0723_0203) {
        return None;
    }
    let descriptor_count = reader.word()? as usize;
    if descriptor_count > reader.bytes.len().saturating_sub(reader.offset) / 36 {
        return None;
    }
    let mut descriptors = Vec::with_capacity(descriptor_count);
    for _ in 0..descriptor_count {
        let site = (
            usize::try_from(reader.u64()?).ok()?,
            usize::try_from(reader.u64()?).ok()?,
        );
        let role = match reader.word()? {
            0 => Role::Resource,
            1 => Role::Sampler,
            _ => return None,
        };
        let static_sampler = match reader.word()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let set = reader.word()?;
        let binding = reader.word()?;
        let kind = match reader.word()? {
            0 => SpirvDescriptorKind::UniformBuffer,
            1 => SpirvDescriptorKind::StorageBuffer,
            2 => SpirvDescriptorKind::SampledImage2d,
            3 => SpirvDescriptorKind::SampledImage3d,
            4 => SpirvDescriptorKind::SampledImageCube,
            5 => SpirvDescriptorKind::SampledImage2dArray,
            6 => SpirvDescriptorKind::StorageImage2d,
            7 => SpirvDescriptorKind::Sampler,
            8 => SpirvDescriptorKind::StorageImage1d,
            9 => SpirvDescriptorKind::StorageImage3d,
            10 => SpirvDescriptorKind::StorageImage1dArray,
            11 => SpirvDescriptorKind::StorageImage2dArray,
            _ => return None,
        };
        descriptors.push(SpirvDescriptor {
            site,
            role,
            static_sampler,
            set,
            binding,
            kind,
        });
    }
    let fallback_count = reader.word()? as usize;
    if fallback_count > reader.bytes.len().saturating_sub(reader.offset) / 4 {
        return None;
    }
    let mut fallback_instructions = Vec::with_capacity(fallback_count);
    for _ in 0..fallback_count {
        let length = reader.word()? as usize;
        let end = reader.offset.checked_add(length)?;
        let fallback = std::str::from_utf8(reader.bytes.get(reader.offset..end)?)
            .ok()?
            .to_owned();
        reader.offset = end;
        fallback_instructions.push(fallback);
    }
    (reader.offset == bytes.len()).then_some(SpirvShader {
        stage,
        words,
        descriptors,
        storage_buffers,
        group_size,
        fallback_instructions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn shader() -> SpirvShader {
        SpirvShader {
            stage: HwStage::Cs,
            words: vec![0x0723_0203, 0x0001_0300, 0, 1, 0],
            descriptors: vec![SpirvDescriptor {
                site: (2, 3),
                role: Role::Resource,
                static_sampler: false,
                set: 1,
                binding: 4,
                kind: SpirvDescriptorKind::StorageImage3d,
            }],
            storage_buffers: 0,
            group_size: (8, 4, 1),
            fallback_instructions: vec!["0x10: v_cmp_eq_u32".to_owned()],
        }
    }

    #[test]
    fn disk_cache_hits_and_invalidates_on_emitter_version() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console shader container";
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        let cached = |version| {
            let converter = Translate {
                translate,
                version,
                ran: AtomicBool::new(false),
            };
            let input = [&build[..], container].concat();
            let path = cache.get_or_convert(&converter, &input).unwrap();
            let result = decode(&std::fs::read(path).unwrap()).unwrap();
            (result, converter)
        };
        let (first, first_converter) = cached(1);
        assert_eq!(first, shader());
        assert!(first_converter.ran.load(Ordering::Relaxed));
        let (second, second_converter) = cached(1);
        assert_eq!(second, shader());
        assert!(!second_converter.ran.load(Ordering::Relaxed));
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        let (new_version, new_version_converter) = cached(2);
        assert_eq!(new_version, shader());
        assert!(new_version_converter.ran.load(Ordering::Relaxed));
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        let encoded = encode(&shader());
        assert_eq!(decode(&encoded), Some(shader()));
        assert_eq!(decode(&encoded[..encoded.len() - 1]), None);
        assert_eq!(decode(&[encoded.as_slice(), &[0]].concat()), None);
    }
}
