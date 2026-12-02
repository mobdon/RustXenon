//! Memory export: a vertex program that writes eA / eM0..4 (Xenos
//! "memexport", used as an improvised compute shader) has those writes run
//! by a compute dispatch before its draw.
//!
//! The draw's own vertex module drops the exports
//! ([`xenon_shader::ShaderInfo::memory_export`]). The exports run from
//! [`xenon_shader::translate_memory_export`]'s module, one invocation per
//! host index of the draw, with the draw's group 0 and its vertex
//! textures. Each invocation appends what it writes to a log buffer
//! (address, value, byte mask per dword; see
//! [`xenon_shader::MEMEXPORT_HEADER_WORDS`]); the batch is submitted and
//! the log read back and written to guest memory at once, so later draws,
//! resolves and the CPU read the exported data, as on the console.
//!
//! Exports run also when the draw rasterizes nothing (no render target,
//! edram mode 0, surface pitch 0, both faces culled), as Xenia runs a
//! memexporting vertex shader whatever the rasterization.

use super::*;

/// Log entries the export log holds at first.
const FIRST_CAPACITY: u32 = 1 << 16;
/// Most log entries (24 MiB, and as much again to read it back): a draw
/// that exports more loses the rest, with a warning.
const MAX_CAPACITY: u32 = 1 << 21;

/// The export log, its readback copy and the export pipelines.
pub(crate) struct MemExport {
    /// Group 2 of an export pipeline: the log.
    layout: wgpu::BindGroupLayout,
    log: wgpu::Buffer,
    read: wgpu::Buffer,
    group: wgpu::BindGroup,
    /// Entries `log` holds.
    capacity: u32,
    /// By vertex program hash and texture mask ([`key_bits`]).
    pipelines: HashMap<(u64, u128), wgpu::ComputePipeline>,
}

impl MemExport {
    fn new(device: &wgpu::Device, capacity: u32) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("memory export log"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let (log, read, group) = Self::buffers(device, &layout, capacity);
        Self {
            layout,
            log,
            read,
            group,
            capacity,
            pipelines: HashMap::default(),
        }
    }

    /// The log of `capacity` entries, its readback buffer and group 2.
    fn buffers(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        capacity: u32,
    ) -> (wgpu::Buffer, wgpu::Buffer, wgpu::BindGroup) {
        let size = 4 * u64::from(log_words(capacity));
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let log = buffer(
            "memory export log",
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        );
        let read = buffer(
            "memory export readback",
            wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        );
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("memory export log"),
            layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: log.as_entire_binding(),
            }],
        });
        (log, read, group)
    }
}

/// Words of a log of `capacity` entries.
fn log_words(capacity: u32) -> u32 {
    xenon_shader::MEMEXPORT_HEADER_WORDS + xenon_shader::MEMEXPORT_ENTRY_WORDS * capacity
}

/// The guest writes in an export log read back (see
/// [`xenon_shader::MEMEXPORT_HEADER_WORDS`]), in log order: the physical
/// byte address (the logged one in [`PHYSICAL_MASK`], as other guest GPU
/// addresses are) and bytes of each entry's written bytes (its mask is whole
/// bytes, one run of them). Also the entries the shader made past the
/// log's capacity, which were dropped.
pub(crate) fn log_writes(words: &[u32]) -> (Vec<(u32, Vec<u8>)>, u32) {
    let header = xenon_shader::MEMEXPORT_HEADER_WORDS as usize;
    let entry = xenon_shader::MEMEXPORT_ENTRY_WORDS as usize;
    let (Some(&made), Some(&capacity)) = (words.first(), words.get(3)) else {
        return (Vec::new(), 0);
    };
    let held = (words.len().saturating_sub(header) / entry).min(capacity as usize);
    let kept = (made as usize).min(held);
    let writes = words[header..header + kept * entry]
        .chunks_exact(entry)
        .filter_map(|e| {
            let (addr, value, mask) = (e[0], e[1], e[2]);
            let bytes = value.to_le_bytes();
            let written: Vec<usize> = (0..4)
                .filter(|k| (mask >> (8 * k)) & 0xFF == 0xFF)
                .collect();
            let (&first, &last) = (written.first()?, written.last()?);
            Some((
                (addr & PHYSICAL_MASK) + first as u32,
                bytes[first..=last].to_vec(),
            ))
        })
        .collect();
    (writes, made - kept as u32)
}

impl Drawer {
    /// Runs the memory exports of draw `d`, whose vertex program `vs`
    /// (translated as `vs_t`) exports memory, and writes them to guest
    /// memory (see the module docs). `expand` and `strip` are the draw's
    /// index expansion and whether it is a strip.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn export_memory(
        &mut self,
        d: &Draw,
        vs: &Program,
        vs_t: &Translated,
        expand: indices::Expand,
        strip: bool,
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<(), Skip> {
        let idx = self.host_indices(d, expand, strip, mem)?;
        if idx.len == 0 {
            return Ok(());
        }
        let groups = idx.len.div_ceil(xenon_shader::MEMEXPORT_WORKGROUP);
        if groups > self.device.limits().max_compute_workgroups_per_dimension {
            return unsupported(format!("memory export draw of {} indices", idx.len));
        }
        let surface = self.regs.get(regs::RB_SURFACE_INFO);
        let size = (surface & 0x3FFF, self.target_rows());
        // As a rectangle list: binding 3 is the indices.
        let parts = self.stage_parts(
            vs_t,
            None,
            vs_t.info.vertex_fetch_consts,
            &idx,
            true,
            size,
            mem,
            report,
        )?;
        let (_, tex_mask) = key_bits(&vs_t.info, &ShaderInfo::default());
        let (g1_layout, _) = self.texture_layout(tex_mask);
        let mut textures = Vec::new();
        for n in (0..32).filter(|n| tex_mask & (1 << n) != 0) {
            let filters = vs_t.info.texture_filters[n as usize];
            textures.push(self.texture(n, filters, slot_kind(tex_mask, n), mem, report)?);
        }
        let g1 = self.texture_group(tex_mask, textures, &g1_layout);
        let (g0, offsets, _) = self.group0_of(&parts.slices)?;
        let pipeline = self.export_pipeline(vs, tex_mask, &g1_layout)?;
        let record_quad = (parts.record_slice.0 / u64::from(QUAD_BYTES)) as u32;
        // A log that fills up grows and the draw's exports run again, so
        // none are lost (lost ones leave stale bytes later draws read).
        let (writes, dropped) = loop {
            let words =
                self.run_exports(&pipeline, &g0, &g1, &offsets, groups, idx.len, record_quad)?;
            let (writes, dropped) = log_writes(&words);
            if dropped == 0 || !self.grow_export_log(words[0]) {
                break (writes, dropped);
            }
        };
        if dropped > 0 {
            report.warn(format!(
                "memory export log full: {dropped} dword writes of a draw dropped"
            ));
        }
        if let (Some(lo), Some(hi)) = (
            writes.iter().map(|w| w.0).min(),
            writes.iter().map(|w| w.0 + w.1.len() as u32).max(),
        ) {
            self.sync(mem, u64::from(lo), u64::from(hi))?;
        }
        for (addr, bytes) in &writes {
            if !mem.write_bytes(*addr, bytes) {
                report.warn(format!("memory export to unmapped 0x{addr:08X}"));
            }
        }
        report.memory_exports += 1;
        Ok(())
    }

    /// Dispatches `groups` workgroups of export `pipeline` for `count`
    /// indices into the export log and returns the log's words, read back.
    #[allow(clippy::too_many_arguments)]
    fn run_exports(
        &mut self,
        pipeline: &wgpu::ComputePipeline,
        g0: &wgpu::BindGroup,
        g1: &wgpu::BindGroup,
        offsets: &[u32],
        groups: u32,
        count: u32,
        record_quad: u32,
    ) -> Result<Vec<u32>, Skip> {
        let mx = self.memexport.as_ref().expect("made with its pipeline");
        let header = [0, count, record_quad, mx.capacity];
        self.queue.write_buffer(&mx.log, 0, &to_bytes(&header));
        let (log, read, group) = (mx.log.clone(), mx.read.clone(), mx.group.clone());
        let dynamic: &[u32] = match self.group0_mode {
            Group0::Record => &[],
            Group0::Dynamic => offsets,
        };
        let pass = self.compute_pass(PassEnd::Key);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, g0, dynamic);
        pass.set_bind_group(1, g1, &[]);
        pass.set_bind_group(2, &group, &[]);
        pass.dispatch_workgroups(groups, 1, 1);
        self.end_pass(PassEnd::Copy);
        let batch = Batch::of(&mut self.batch, &self.device);
        (batch.enc).copy_buffer_to_buffer(&log, 0, &read, 0, log.size());
        // shortcut: one GPU wait per exporting draw; keep the log for the
        // next guest read if titles export in many draws a frame.
        self.flush()?;
        let index = self.submitter.wait_for(self.submitter.sent());
        let words = self.map_read(&read, index).map_err(Skip::Fatal)?;
        Ok(words
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect())
    }

    /// A draw that rasterizes nothing (edram mode 0 or surface pitch 0):
    /// only its memory exports run, if its vertex program has any. Never
    /// counted as drawn.
    pub(crate) fn export_only(
        &mut self,
        d: &Draw,
        mem: &mut Tracked,
        report: &mut Report,
    ) -> Result<bool, Skip> {
        if self.regs.get(regs::VGT_OUTPUT_PATH_CNTL) & 3 != 0 {
            return Ok(false);
        }
        let (Ok((topology, expand)), Some(vs)) = (indices::topology(d.primitive), self.vs.clone())
        else {
            return Ok(false);
        };
        // A program that cannot be translated is reported by the draws
        // that rasterize it.
        let vs_t = match self.translate(&vs, ShaderStage::Vertex, None) {
            Ok(Some(t)) if t.info.memory_export => t,
            Ok(_) | Err(Skip::Unsupported(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        self.export_memory(d, &vs, &vs_t, expand, is_strip(topology), mem, report)?;
        Ok(false)
    }

    /// The export pipeline of vertex program `vs` with texture mask
    /// `tex_mask`, made (with the export log) at first use.
    fn export_pipeline(
        &mut self,
        vs: &Program,
        tex_mask: u128,
        g1_layout: &wgpu::BindGroupLayout,
    ) -> Result<wgpu::ComputePipeline, Skip> {
        let device = self.device.clone();
        let mx = (self.memexport).get_or_insert_with(|| MemExport::new(&device, FIRST_CAPACITY));
        if let Some(p) = mx.pipelines.get(&(vs.hash, tex_mask)) {
            return Ok(p.clone());
        }
        let t0 = Instant::now();
        let t = xenon_shader::translate_memory_export(&vs.words, self.group0_mode)
            .map_err(|e| Skip::Unsupported(format!("memory export shader: {e}")))?;
        let module = create_module(&device, true, t.wgsl).map_err(Skip::Unsupported)?;
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("memory export"),
            bind_group_layouts: &[Some(&self.group0), Some(g1_layout), Some(&mx.layout)],
            immediate_size: 0,
        });
        let p = validated_on(&device, "memory export pipeline", |dev| {
            dev.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("memory export"),
                layout: Some(&layout),
                module: &module,
                entry_point: Some(xenon_shader::MEMEXPORT_ENTRY),
                compilation_options: Default::default(),
                cache: None,
            })
        })
        .map_err(Skip::Unsupported)?;
        mx.pipelines.insert((vs.hash, tex_mask), p.clone());
        self.pipeline_made(t0);
        self.timings.pipelines_created += 1;
        Ok(p)
    }

    /// Makes the export log big enough for `entries`, up to
    /// [`MAX_CAPACITY`]; false when it cannot grow.
    fn grow_export_log(&mut self, entries: u32) -> bool {
        let Some(mx) = self.memexport.as_mut() else {
            return false;
        };
        let capacity = entries.next_power_of_two().clamp(mx.capacity, MAX_CAPACITY);
        if capacity > mx.capacity {
            (mx.log, mx.read, mx.group) = MemExport::buffers(&self.device, &mx.layout, capacity);
            mx.capacity = capacity;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Header (made, count, record, capacity) and `entries`.
    fn log(made: u32, capacity: u32, entries: &[[u32; 3]]) -> Vec<u32> {
        let mut w = vec![made, 7, 0, capacity];
        w.extend(entries.iter().flatten());
        w
    }

    #[test]
    fn log_writes_take_the_masked_bytes() {
        let words = log(
            3,
            4,
            &[
                [0x100, 0x4433_2211, u32::MAX],
                [0x204, 0x00BB_0000, 0x00FF_0000],
                [0x208, 0xDDCC_0000, 0xFFFF_0000],
            ],
        );
        let (writes, dropped) = log_writes(&words);
        assert_eq!(dropped, 0);
        assert_eq!(
            writes,
            vec![
                (0x100, vec![0x11, 0x22, 0x33, 0x44]),
                (0x206, vec![0xBB]),
                (0x20A, vec![0xCC, 0xDD]),
            ]
        );
    }

    /// An address above the physical range (a mirror the guest maps) is
    /// written in it, as other guest GPU addresses are read.
    #[test]
    fn log_writes_mask_to_physical_addresses() {
        let words = log(1, 1, &[[0xA000_0100, 0x00BB_0000, 0x00FF_0000]]);
        assert_eq!(log_writes(&words).0, vec![(0x102, vec![0xBB])]);
    }

    #[test]
    fn log_writes_past_the_capacity_are_dropped() {
        let words = log(5, 2, &[[0x100, 1, u32::MAX], [0x104, 2, u32::MAX]]);
        let (writes, dropped) = log_writes(&words);
        assert_eq!(writes.len(), 2);
        assert_eq!(dropped, 3);
        // A log cut short (or its header) never reads past its words.
        let (writes, dropped) = log_writes(&words[..7]);
        assert_eq!((writes.len(), dropped), (1, 4));
        assert_eq!(log_writes(&[]), (Vec::new(), 0));
    }

    #[test]
    fn log_entries_without_a_written_byte_write_nothing() {
        let (writes, _) = log_writes(&log(1, 1, &[[0x100, 0x1234, 0]]));
        assert!(writes.is_empty());
    }

    #[test]
    fn log_size_follows_the_shader_layout() {
        assert_eq!(log_words(2), 4 + 3 * 2);
    }
}
