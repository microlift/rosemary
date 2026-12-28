use super::*;

pub(crate) fn new_encoder(command_buffer: Id, kind: Kind) -> Id {
    stats::count(Counter::Encoders);
    if kind == Kind::Compute {
        // Dispatches are not tracked by what they touch, so they wait for
        // all the work before them. Blits wait copy by copy.
        // SAFETY: an encoder is only made by a command buffer of this crate's.
        unsafe { object::body::<CommandBuffer>(command_buffer) }.flush_hazards();
    }
    let (bound, set_cache, wanted, dynamic_offsets, descriptor_scratch, attachments) =
        Encoder::scratch_fields(super::EncoderScratch::take());
    // An encoder is vended autoreleased, as Metal vends one, and reads its
    // command buffer for as long as it lives - so it holds a reference to it
    // rather than trusting the guest to outlive the encoder it made.
    objc::arc::autorelease(object::make_with(c"RosemaryMTLCommandEncoder", move || {
        Encoder {
            command_buffer: objc::arc::retain(command_buffer),
            kind,
            concurrent: false,
            ordered: std::cell::Cell::new(Ordered::Not),
            compute_pipeline: std::ptr::null_mut(),
            render_pipeline: std::ptr::null_mut(),
            depth_state: std::ptr::null_mut(),
            buffers: [[BufferBinding::default(); SLOTS]; STAGES],
            textures: [[std::ptr::null_mut(); SLOTS]; STAGES],
            samplers: [[std::ptr::null_mut(); SLOTS]; STAGES],
            stencil_reference: 0,
            cull_mode: 0,
            winding: 0,
            fill_mode: 0,
            depth_clip: 0,
            depth_bias: RecordedDepthBias::default(),
            viewports: ViewportState::default(),
            in_render_pass: false,
            lazy: None,
            sub_encoder: false,
            inheritance: None,
            resolve_mask: 0,
            depth_resolve: None,
            pending_copies: Vec::new(),
            pending_depth_stencil_bridges: Vec::new(),
            capture_targets: Vec::new(),
            capture_pass: None,
            visibility: None,
            render_variant: None,
            variant_stale: true,
            render_dynamic: None,
            compute_variant: None,
            attachments,
            copies: Hazards::default(),
            copy_accesses: CopyAccesses::default(),
            writes_elsewhere: false,
            bound,
            set_cache,
            wanted,
            resolved: std::ptr::null(),
            dirty: SlotSet::default(),
            dynamic_offsets,
            vertex_buffers: [(vk::Buffer::null(), 0); SLOTS],
            index_buffer: (vk::Buffer::null(), 0, vk::IndexType::UINT16),
            descriptor_scratch,
        }
    }))
}

/// `-[MTLCommandEncoder dealloc]`.
///
/// An encoder binds nothing of its own: the command buffer retains every
/// resource bound through it, because that is the object whose recording still
/// refers to them. What is left is the reference to that command buffer.
pub(super) unsafe extern "C" fn encoder_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { object::body::<Encoder>(receiver) };
    objc::arc::release(std::mem::replace(
        &mut encoder.command_buffer,
        std::ptr::null_mut(),
    ));
    encoder.give_back_scratch();
    // SAFETY: the body was established by `object::make` and is not read again.
    unsafe { std::ptr::drop_in_place(encoder as *mut Encoder) };
    objc::arc::finalize(receiver);
}

pub(super) fn bind_point_slot(bind_point: vk::PipelineBindPoint) -> usize {
    usize::from(bind_point == vk::PipelineBindPoint::GRAPHICS)
}

pub(super) unsafe extern "C" fn end_encoding(receiver: Id, _sel: Sel) {
    // SAFETY: an encoder of this crate's.
    let encoder = unsafe { object::body::<Encoder>(receiver) };
    if encoder.sub_encoder {
        // The pass belongs to the parallel encoder, which ends it; this
        // encoder's recording is a secondary command buffer, closed here so
        // the parallel encoder only has to execute it.
        if encoder.in_render_pass {
            encoder.in_render_pass = false;
            close_secondary(encoder.command());
        }
        return;
    }
    let mut recorded = true;
    if encoder.in_render_pass {
        let command = encoder.command();
        command
            .occlusion
            .end(&command.gpu.device, command.command_buffer);
        if encoder.lazy.is_some() {
            recorded = encoder.end_lazy_pass();
        } else {
            // A pass began when the encoder was made.
            end_pass(command.gpu, command.command_buffer);
        }
        encoder.in_render_pass = false;
        visibility::resolve(encoder);
        let mut bridges = std::mem::take(&mut encoder.pending_depth_stencil_bridges);
        let copies = std::mem::take(&mut encoder.pending_copies);
        if !bridges.is_empty() || !copies.is_empty() {
            // The copies read what the pass just drew.
            for &(image, aspect) in &encoder.attachments {
                command
                    .hazards
                    .note_written(image, aspect, ATTACHMENT_WRITES);
            }
            command.flush_hazards();
        }
        for bridge in &mut bridges {
            if let Err(reason) = record_depth_stencil_bridge(command, bridge, false) {
                gpu::trace(format!("depth/stencil bridge store failed: {reason}"));
                continue;
            }
            command.hazards.note_written(
                bridge.original,
                bridge.aspect,
                vk::AccessFlags::TRANSFER_WRITE,
            );
        }
        for copy in copies {
            let source = vk::ImageSubresourceLayers {
                aspect_mask: copy.aspect,
                mip_level: copy.source_level,
                base_array_layer: copy.source_slice,
                layer_count: 1,
            };
            let destination = vk::ImageSubresourceLayers {
                aspect_mask: copy.aspect,
                mip_level: copy.destination_level,
                base_array_layer: copy.destination_slice,
                layer_count: 1,
            };
            let extent = vk::Extent3D {
                width: copy.width,
                height: copy.height,
                depth: 1,
            };
            let region = vk::ImageCopy::default()
                .src_subresource(source)
                .dst_subresource(destination)
                .extent(extent);
            // SAFETY: recording into this command buffer, outside the pass.
            unsafe {
                command.gpu.device.cmd_copy_image(
                    command.command_buffer,
                    copy.source,
                    vk::ImageLayout::GENERAL,
                    copy.destination,
                    vk::ImageLayout::GENERAL,
                    &[region],
                )
            };
        }
        // Captures write buffers.
        encoder.writes_elsewhere |= encoder.capture_pass.is_some();
        let targets = std::mem::take(&mut encoder.capture_targets);
        if let Some(pass) = encoder.capture_pass.take() {
            for target in &targets {
                if let Some(capture) = crate::capture::record(
                    command.gpu,
                    command.command_buffer,
                    pass,
                    "post",
                    target,
                ) {
                    command.captures.push(capture);
                }
            }
        }
    }
    if encoder.lazy.is_some() && !encoder.writes_elsewhere {
        if recorded {
            encoder.leave_pending();
        }
        encoder.lazy = None;
        return;
    }
    if encoder.kind == Kind::Blit && !encoder.writes_elsewhere {
        encoder.leave_copies_pending();
        return;
    }
    encoder.lazy = None;
    if recorded {
        encoder.barrier();
    }
}

/// Whether two entries write one binding - a buffer both stages declare -
/// where only writing every entry, in order, says which one wins.
fn repeats_a_binding(entries: &[DescriptorEntry]) -> bool {
    entries.iter().enumerate().any(|(at, entry)| {
        entries[..at]
            .iter()
            .any(|other| other.binding == entry.binding)
    })
}

/// Report a resource the pipeline declares which nothing satisfies.
///
/// The draw is still recorded: see [`Encoder::collect_writes`].
fn unbound(binding: &metal_translate::ResourceBinding, what: &str, represented: bool) {
    let result = if represented {
        "it is represented by a null descriptor"
    } else {
        "its descriptor keeps whatever the set last held"
    };
    gpu::trace_once(format_args!("a shader resource {what}; {result}"));
    gpu::trace(format_args!(
        "{:?} at Metal index {} of set {} {what}",
        binding.kind, binding.metal_index, binding.descriptor_set
    ));
}

impl Encoder {
    pub(super) fn command<'a>(&self) -> &'a mut CommandBuffer {
        // SAFETY: the encoder holds the command buffer which made it.
        unsafe { object::body::<CommandBuffer>(self.command_buffer) }
    }

    /// Record one draw or dispatch, timed under `ROSEMARY_METAL_PROFILE`.
    pub(super) fn record(&self, body: impl FnOnce()) {
        self.ordered.set(Ordered::Not);
        let command = self.command();
        let Some(profile) = &command.profile else {
            return body();
        };
        let label = match self.kind {
            // SAFETY: only pipeline states of this crate's are ever bound.
            Kind::Render => unsafe { object::body::<RenderPipeline>(self.render_pipeline) }
                .profile_label
                .as_ref(),
            Kind::Compute => unsafe { object::body::<ComputePipeline>(self.compute_pipeline) }
                .profile_label
                .as_ref(),
            Kind::Blit => None,
        };
        match label {
            Some(label) => profile.span(&command.gpu.device, command.command_buffer, label, body),
            None => body(),
        }
    }

    /// Record work timed under a fixed name rather than the bound pipeline's.
    pub(super) fn record_named(&self, name: &'static str, body: impl FnOnce()) {
        self.ordered.set(Ordered::Not);
        let command = self.command();
        match &command.profile {
            Some(profile) => profile.span(
                &command.gpu.device,
                command.command_buffer,
                &crate::profile::named(name),
                body,
            ),
            None => body(),
        }
    }

    /// Record work timed under an explicit label, or untimed without one.
    pub(super) fn record_as(&self, label: Option<std::sync::Arc<str>>, body: impl FnOnce()) {
        self.ordered.set(Ordered::Not);
        let command = self.command();
        match (&command.profile, label) {
            (Some(profile), Some(label)) => {
                profile.span(&command.gpu.device, command.command_buffer, &label, body)
            }
            _ => body(),
        }
    }

    /// Write the descriptor sets one pipeline's resources need and bind them.
    ///
    /// `false` only where no descriptor set could be allocated at all, which
    /// is the caller's cue to record nothing: there is no set to bind, so the
    /// draw would consume whichever one the bind point last held.
    #[must_use]
    pub(super) fn bind_resources(
        &mut self,
        resources: &[metal_translate::ResourceBinding],
        inline_samplers: &[vk::Sampler],
        layouts: &Layouts,
        bind_point: vk::PipelineBindPoint,
    ) -> bool {
        let start = stats::enabled().then(std::time::Instant::now);
        let bound = self.bind_resources_inner(resources, inline_samplers, layouts, bind_point);
        if let Some(start) = start {
            stats::add(Counter::BindMicros, start.elapsed().as_micros() as u64);
        }
        bound
    }

    #[must_use]
    pub(super) fn bind_resources_inner(
        &mut self,
        resources: &[metal_translate::ResourceBinding],
        inline_samplers: &[vk::Sampler],
        layouts: &Layouts,
        bind_point: vk::PipelineBindPoint,
    ) -> bool {
        // A set whose slots are as the last draw with this pipeline left them
        // is already bound or pushed with what this one needs.
        let stale = if std::ptr::eq(self.resolved, layouts) {
            // The guest can re-encode a resource without rebinding its parent.
            std::array::from_fn(|i| layouts.indirect[i] || layouts.reads[i].intersects(&self.dirty))
        } else {
            [true; SETS]
        };
        if !stale.contains(&true) {
            return true;
        }
        // Until every stale set is bound, the bind point holds no pipeline's
        // resources in full.
        self.resolved = std::ptr::null();
        let Some(used) = self.collect_writes(resources, inline_samplers, layouts, &stale) else {
            gpu::trace_once(
                "invalid or unavailable argument buffer resource; draw or dispatch rejected",
            );
            return false;
        };
        let push_compatible = self.bound[bind_point_slot(bind_point)].layouts == layouts.sets;
        let Some(sets) = self.materialize_sets(&layouts.sets, &used, &stale, layouts.push_set)
        else {
            gpu::trace_once(
                "a descriptor set could not be allocated, so the draw or dispatch which needed \
                 it is not recorded",
            );
            return false;
        };
        self.bind_sets(&used, &sets, &layouts.sets, layouts.pipeline, bind_point);
        if let Some(index) = layouts
            .push_set
            .filter(|index| used[*index] && stale[*index])
        {
            self.push_set(
                index,
                layouts.sets[index],
                layouts.pipeline,
                bind_point,
                push_compatible,
            );
        }
        self.resolved = layouts;
        self.dirty = SlotSet::default();
        true
    }

    fn indirect_resource(
        &mut self,
        parent: BufferBinding,
        at: u32,
        resource: ResourceKind,
    ) -> Option<(Id, u64)> {
        use crate::argument::{self, Kind};
        use metal_translate::ir::{ARGUMENT_HANDLE_SIZE, ARGUMENT_POINTER_SIZE};
        let kind = match resource {
            ResourceKind::Buffer => Kind::Buffer,
            ResourceKind::Texture => Kind::Texture,
            ResourceKind::Sampler => Kind::Sampler,
            _ => return None,
        };
        let width = if kind == Kind::Buffer {
            ARGUMENT_POINTER_SIZE
        } else {
            ARGUMENT_HANDLE_SIZE
        };
        let start = parent.offset.checked_add(u64::from(at))?;
        if parent.object.is_null() || start.checked_add(u64::from(width))? > parent.end {
            return None;
        }
        let buffer = unsafe { object::body_ref::<Buffer>(parent.object) };
        if buffer.inner.contents.is_null() || buffer.inner.private {
            return None;
        }
        // SAFETY: the bound buffer is retained and both words are in range.
        let record = unsafe { buffer.inner.contents.add(start as usize).cast::<u64>() };
        let token = unsafe { record.read_unaligned() };
        let gpu = self.command().gpu;
        if token == 0 {
            return Some((std::ptr::null_mut(), 0));
        }
        let id = argument::resolve(token, kind, gpu)?;
        self.command().retain(id);
        objc::arc::release(id);
        let offset = if kind == Kind::Buffer {
            let offset = unsafe { record.add(1).read_unaligned() };
            let target = unsafe { object::body_ref::<Buffer>(id) };
            if offset >= target.inner.length
                || !offset.is_multiple_of(gpu.limits.min_storage_buffer_offset_alignment.max(1))
            {
                return None;
            }
            offset
        } else {
            0
        };
        if kind == Kind::Texture {
            self.note_read(id);
        }
        Some((id, offset))
    }

    /// Gather each binding of a `stale` set into the descriptor writes that
    /// set wants, and report which sets the pipeline actually uses.
    ///
    /// With robustness2, a resource the pipeline declares but the guest never
    /// bound becomes an explicit null descriptor. Vulkan does not admit null
    /// standalone samplers, so those use the device's neutral sampler; the
    /// paired null image still supplies the defined zero result. Without the
    /// feature, retain the old skip fallback until reflection carries enough
    /// descriptor shape to create matching placeholder images.
    fn collect_writes(
        &mut self,
        resources: &[metal_translate::ResourceBinding],
        inline_samplers: &[vk::Sampler],
        layouts: &Layouts,
        stale: &[bool; SETS],
    ) -> Option<[bool; SETS]> {
        let gpu = self.command().gpu;
        let (null_descriptors, null_sampler) = (gpu.null_descriptors, gpu.null_sampler);
        let mut used = [false; SETS];
        for (wanted, _) in self
            .wanted
            .iter_mut()
            .zip(stale)
            .filter(|(_, stale)| **stale)
        {
            wanted.clear();
        }
        debug_assert_eq!(resources.len(), inline_samplers.len());
        for (binding, inline_sampler) in resources.iter().zip(inline_samplers) {
            let set = binding.descriptor_set as usize;
            if set >= SETS {
                // Rejected by `layouts_for`, so not reachable through a
                // pipeline which exists.
                continue;
            }
            used[set] = true;
            if !stale[set] {
                continue;
            }
            let slot = stage_slot(binding.stage);
            let index = binding.metal_index as usize;
            let Some(kind) = binding_type(binding, layouts) else {
                continue;
            };
            let indirect = match binding.argument_offset {
                Some(at) => Some(self.indirect_resource(
                    self.buffers[slot].get(index).copied()?,
                    at,
                    binding.kind,
                )?),
                None => None,
            };
            let dynamic = kind == vk::DescriptorType::STORAGE_BUFFER_DYNAMIC;
            let mut dynamic_offset = 0;
            let (handle, offset, range) = match binding.kind {
                ResourceKind::Buffer => {
                    let bound = match indirect {
                        Some((id, offset)) if !id.is_null() => {
                            let body = unsafe { object::body_ref::<Buffer>(id) };
                            BufferBinding {
                                buffer: body.device_buffer(),
                                offset,
                                end: body.inner.length,
                                object: id,
                                ..Default::default()
                            }
                        }
                        Some(_) => BufferBinding::default(),
                        None => self.buffers[slot].get(index).copied().unwrap_or_default(),
                    };
                    if bound.buffer == vk::Buffer::null() {
                        let what = if index < SLOTS {
                            "has no buffer bound to it"
                        } else {
                            "is past the Metal buffer index this encoder tracks"
                        };
                        unbound(binding, what, null_descriptors);
                        if !null_descriptors {
                            continue;
                        }
                    }
                    use vk::Handle;
                    if bound.buffer == vk::Buffer::null() {
                        (bound.buffer.as_raw(), 0, vk::WHOLE_SIZE)
                    } else if dynamic && bound.uploaded {
                        // The chunk from its start, moved to the copy by the
                        // dynamic offset: the descriptor is then the same for
                        // every copy in the chunk.
                        dynamic_offset = bound.offset as u32;
                        (bound.buffer.as_raw(), 0, bound.range)
                    } else {
                        (
                            bound.buffer.as_raw(),
                            bound.offset.min(bound.end),
                            bound.range,
                        )
                    }
                }
                ResourceKind::Texture => {
                    let bound = indirect.map(|(id, _)| id).unwrap_or_else(|| {
                        self.textures[slot]
                            .get(index)
                            .copied()
                            .unwrap_or(std::ptr::null_mut())
                    });
                    if bound.is_null() {
                        let what = if index < SLOTS {
                            "has no texture bound to it"
                        } else {
                            "is past the Metal texture index this encoder tracks"
                        };
                        unbound(binding, what, null_descriptors);
                        if !null_descriptors {
                            continue;
                        }
                        (0, 0, 0)
                    } else {
                        // SAFETY: only a texture of this crate's is ever bound.
                        let texture = unsafe { object::body_ref::<Texture>(bound) };
                        use vk::Handle;
                        let is_texel_buffer = texture.texel_view != vk::BufferView::null();
                        if is_texel_buffer != binding.texel_buffer {
                            let what = match binding.texel_buffer {
                                true => "is a texture_buffer bound to a texture with an image",
                                false => "is a texture bound to a texture buffer",
                            };
                            unbound(binding, what, null_descriptors);
                            if !null_descriptors {
                                continue;
                            }
                            (0, 0, 0)
                        } else if is_texel_buffer {
                            (texture.texel_view.as_raw(), 0, 0)
                        } else if binding.cube_faces {
                            match texture.cube_faces_view() {
                                Ok(view) => (view.as_raw(), 0, 0),
                                Err(reason) => {
                                    unbound(
                                        binding,
                                        &format!("is a cube without a view of its faces: {reason}"),
                                        null_descriptors,
                                    );
                                    if !null_descriptors {
                                        continue;
                                    }
                                    (0, 0, 0)
                                }
                            }
                        } else {
                            (texture.image.view.as_raw(), 0, 0)
                        }
                    }
                }
                ResourceKind::Sampler if binding.inline_sampler.is_some() => {
                    let made = *inline_sampler;
                    use vk::Handle;
                    if made == vk::Sampler::null() {
                        unbound(
                            binding,
                            "is a constexpr sampler the device cannot make",
                            null_descriptors,
                        );
                        if !null_descriptors {
                            continue;
                        }
                        (null_sampler.as_raw(), 0, 0)
                    } else {
                        (made.as_raw(), 0, 0)
                    }
                }
                ResourceKind::Sampler => {
                    let bound = indirect.map(|(id, _)| id).unwrap_or_else(|| {
                        self.samplers[slot]
                            .get(index)
                            .copied()
                            .unwrap_or(std::ptr::null_mut())
                    });
                    if bound.is_null() {
                        let what = if index < SLOTS {
                            "has no sampler bound to it"
                        } else {
                            "is past the Metal sampler index this encoder tracks"
                        };
                        unbound(binding, what, null_descriptors);
                        if !null_descriptors {
                            continue;
                        }
                        use vk::Handle;
                        (null_sampler.as_raw(), 0, 0)
                    } else {
                        // SAFETY: only a sampler state of this crate's is bound.
                        let sampler = unsafe { object::body::<SamplerState>(bound) };
                        use vk::Handle;
                        (sampler.sampler.as_raw(), 0, 0)
                    }
                }
                _ => continue,
            };
            self.wanted[set].push(DescriptorEntry {
                binding: binding.binding,
                kind,
                handle,
                offset,
                range,
                dynamic_offset,
            });
        }
        if stale[BUFFER_SET] {
            // One offset per dynamic binding of the layout, in binding order,
            // including one nothing satisfied.
            self.dynamic_offsets.clear();
            for binding in &layouts.dynamic {
                let offset = self.wanted[BUFFER_SET]
                    .iter()
                    .rev()
                    .find(|entry| entry.binding == *binding)
                    .map_or(0, |entry| entry.dynamic_offset);
                self.dynamic_offsets.push(offset);
            }
        }
        Some(used)
    }

    /// Allocate or reuse a descriptor set per used set index, writing it only
    /// when no set this command buffer wrote already holds its contents.
    fn materialize_sets(
        &mut self,
        layouts: &[vk::DescriptorSetLayout; SETS],
        used: &[bool; SETS],
        stale: &[bool; SETS],
        push_set: Option<usize>,
    ) -> Option<[vk::DescriptorSet; SETS]> {
        let command = self.command();
        let gpu = command.gpu;
        // A set whose layout and contents match the one this encoder last
        // wrote is still valid: nothing writes a set once a draw has used it.
        let mut sets = [vk::DescriptorSet::null(); SETS];
        let mut fresh = [false; SETS];
        for index in 0..SETS {
            if !used[index] || push_set == Some(index) {
                continue;
            }
            let cache = &mut self.set_cache[index];
            if !stale[index] {
                sets[index] = cache.set;
                continue;
            }
            if cache.set != vk::DescriptorSet::null()
                && cache.layout == layouts[index]
                && cache.entries == self.wanted[index]
            {
                sets[index] = cache.set;
                continue;
            }
            if let Some(set) = command.written_set(layouts[index], &self.wanted[index]) {
                cache.layout = layouts[index];
                cache.set = set;
                std::mem::swap(&mut cache.entries, &mut self.wanted[index]);
                sets[index] = set;
                continue;
            }
            let set = command.allocate_set(layouts[index])?;
            cache.layout = layouts[index];
            cache.set = set;
            std::mem::swap(&mut cache.entries, &mut self.wanted[index]);
            sets[index] = set;
            fresh[index] = true;
        }

        if fresh.iter().any(|fresh| *fresh) {
            let mut scratch = std::mem::take(&mut self.descriptor_scratch);
            scratch.clear();
            let super::DescriptorScratch {
                buffer_infos,
                image_infos,
                texel_views,
            } = &mut scratch;
            for index in (0..SETS).filter(|index| fresh[*index]) {
                for entry in &self.set_cache[index].entries {
                    use vk::Handle;
                    match entry.kind {
                        vk::DescriptorType::UNIFORM_TEXEL_BUFFER
                        | vk::DescriptorType::STORAGE_TEXEL_BUFFER => {
                            texel_views.push(vk::BufferView::from_raw(entry.handle))
                        }
                        vk::DescriptorType::STORAGE_BUFFER
                        | vk::DescriptorType::STORAGE_BUFFER_DYNAMIC => buffer_infos.push(
                            vk::DescriptorBufferInfo::default()
                                .buffer(vk::Buffer::from_raw(entry.handle))
                                .offset(entry.offset)
                                .range(entry.range),
                        ),
                        vk::DescriptorType::SAMPLER => image_infos.push(
                            vk::DescriptorImageInfo::default()
                                .sampler(vk::Sampler::from_raw(entry.handle)),
                        ),
                        _ => image_infos.push(
                            vk::DescriptorImageInfo::default()
                                .image_view(vk::ImageView::from_raw(entry.handle))
                                .image_layout(vk::ImageLayout::GENERAL),
                        ),
                    }
                }
            }
            let (mut next_buffer, mut next_image, mut next_texel) = (0, 0, 0);
            let mut writes = Vec::with_capacity(buffer_infos.len() + image_infos.len());
            for index in (0..SETS).filter(|index| fresh[*index]) {
                for entry in &self.set_cache[index].entries {
                    let write = vk::WriteDescriptorSet::default()
                        .dst_set(sets[index])
                        .dst_binding(entry.binding)
                        .descriptor_type(entry.kind);
                    writes.push(match entry.kind {
                        vk::DescriptorType::UNIFORM_TEXEL_BUFFER
                        | vk::DescriptorType::STORAGE_TEXEL_BUFFER => {
                            next_texel += 1;
                            write.texel_buffer_view(std::slice::from_ref(
                                &texel_views[next_texel - 1],
                            ))
                        }
                        vk::DescriptorType::STORAGE_BUFFER
                        | vk::DescriptorType::STORAGE_BUFFER_DYNAMIC => {
                            next_buffer += 1;
                            write.buffer_info(std::slice::from_ref(&buffer_infos[next_buffer - 1]))
                        }
                        _ => {
                            next_image += 1;
                            write.image_info(std::slice::from_ref(&image_infos[next_image - 1]))
                        }
                    });
                }
            }
            if !writes.is_empty() {
                // SAFETY: every referenced info lives across the call, and the
                // sets are fresh, so no recorded command refers to them yet.
                unsafe { gpu.device.update_descriptor_sets(&writes, &[]) };
            }
            for index in (0..SETS).filter(|index| fresh[*index]) {
                command.remember_set(layouts[index], &self.set_cache[index].entries, sets[index]);
            }
            drop(writes);
            self.descriptor_scratch = scratch;
        }
        Some(sets)
    }

    /// Record one set directly into the command buffer. Its contents belong
    /// to the bind point and remain live until an incompatible layout disturbs
    /// them, so an unchanged draw can skip the command just like a bound set.
    ///
    /// Vulkan lets pushed descriptors be updated incrementally, so a draw
    /// which changes one buffer of an otherwise identical set pushes that
    /// buffer alone rather than the whole set again.
    fn push_set(
        &mut self,
        index: usize,
        layout: vk::DescriptorSetLayout,
        pipeline_layout: vk::PipelineLayout,
        bind_point: vk::PipelineBindPoint,
        compatible: bool,
    ) {
        let cache = &self.set_cache[index];
        let entries = &self.wanted[index];
        // What the bind point already holds is the cached push, only where
        // nothing disturbed it and the last write here was a push.
        let live = compatible && cache.layout == layout && cache.set == vk::DescriptorSet::null();
        if live && cache.entries == *entries {
            return;
        }
        let incremental = live
            && cache.entries.len() == entries.len()
            && cache
                .entries
                .iter()
                .zip(entries)
                .all(|(old, new)| (old.binding, old.kind) == (new.binding, new.kind))
            && !repeats_a_binding(entries);
        let changed = entries
            .iter()
            .enumerate()
            .filter(|(at, entry)| !incremental || cache.entries[*at] != **entry)
            .map(|(_, entry)| entry);

        let mut scratch = std::mem::take(&mut self.descriptor_scratch);
        scratch.clear();
        let super::DescriptorScratch {
            buffer_infos,
            image_infos,
            texel_views,
        } = &mut scratch;
        for entry in changed.clone() {
            use vk::Handle;
            match entry.kind {
                vk::DescriptorType::UNIFORM_TEXEL_BUFFER
                | vk::DescriptorType::STORAGE_TEXEL_BUFFER => {
                    texel_views.push(vk::BufferView::from_raw(entry.handle))
                }
                vk::DescriptorType::STORAGE_BUFFER => buffer_infos.push(
                    vk::DescriptorBufferInfo::default()
                        .buffer(vk::Buffer::from_raw(entry.handle))
                        .offset(entry.offset)
                        .range(entry.range),
                ),
                vk::DescriptorType::SAMPLER => image_infos.push(
                    vk::DescriptorImageInfo::default().sampler(vk::Sampler::from_raw(entry.handle)),
                ),
                _ => image_infos.push(
                    vk::DescriptorImageInfo::default()
                        .image_view(vk::ImageView::from_raw(entry.handle))
                        .image_layout(vk::ImageLayout::GENERAL),
                ),
            }
        }
        let (mut next_buffer, mut next_image, mut next_texel) = (0, 0, 0);
        let mut writes = Vec::with_capacity(buffer_infos.len() + image_infos.len());
        for entry in changed {
            let write = vk::WriteDescriptorSet::default()
                .dst_binding(entry.binding)
                .descriptor_type(entry.kind);
            writes.push(match entry.kind {
                vk::DescriptorType::UNIFORM_TEXEL_BUFFER
                | vk::DescriptorType::STORAGE_TEXEL_BUFFER => {
                    next_texel += 1;
                    write.texel_buffer_view(std::slice::from_ref(&texel_views[next_texel - 1]))
                }
                vk::DescriptorType::STORAGE_BUFFER => {
                    next_buffer += 1;
                    write.buffer_info(std::slice::from_ref(&buffer_infos[next_buffer - 1]))
                }
                _ => {
                    next_image += 1;
                    write.image_info(std::slice::from_ref(&image_infos[next_image - 1]))
                }
            });
        }
        let command = self.command();
        let api = command
            .gpu
            .push_descriptor_api()
            .expect("a push layout requires VK_KHR_push_descriptor");
        // SAFETY: every referenced info lives across the call, the selected
        // layout is the pipeline's unique push layout, and recording is live.
        unsafe {
            api.cmd_push_descriptor_set(
                command.command_buffer,
                bind_point,
                pipeline_layout,
                index as u32,
                &writes,
            )
        };
        stats::add(Counter::PushDescriptorWrites, writes.len() as u64);
        drop(writes);
        self.descriptor_scratch = scratch;
        let cache = &mut self.set_cache[index];
        cache.layout = layout;
        cache.set = vk::DescriptorSet::null();
        std::mem::swap(&mut cache.entries, &mut self.wanted[index]);
    }

    /// Bind the sets the pipeline uses, skipping any already bound under a
    /// compatible layout with the same dynamic offsets.
    fn bind_sets(
        &mut self,
        used: &[bool; SETS],
        sets: &[vk::DescriptorSet; SETS],
        layouts: &[vk::DescriptorSetLayout; SETS],
        pipeline_layout: vk::PipelineLayout,
        bind_point: vk::PipelineBindPoint,
    ) {
        let command = self.command();
        let gpu = command.gpu;
        // Pipeline layouts built from the same set layouts are compatible, so
        // a set already bound under an identical shape stays bound.
        let bound = &mut self.bound[bind_point_slot(bind_point)];
        let compatible = bound.layouts == *layouts;
        if !compatible {
            bound.layouts = *layouts;
            bound.sets = [vk::DescriptorSet::null(); SETS];
            bound.offsets.clear();
        }
        for index in (0..SETS).filter(|index| used[*index]) {
            if sets[index] == vk::DescriptorSet::null() {
                // The push set, which `push_set` records.
                continue;
            }
            let offsets: &[u32] = match index {
                BUFFER_SET => &self.dynamic_offsets,
                _ => &[],
            };
            if bound.sets[index] == sets[index] && (index != BUFFER_SET || bound.offsets == offsets)
            {
                continue;
            }
            bound.sets[index] = sets[index];
            if index == BUFFER_SET {
                bound.offsets.clear();
                bound.offsets.extend_from_slice(offsets);
            }
            // SAFETY: recording into this command buffer.
            unsafe {
                gpu.device.cmd_bind_descriptor_sets(
                    command.command_buffer,
                    bind_point,
                    pipeline_layout,
                    index as u32,
                    &[sets[index]],
                    offsets,
                )
            };
        }
    }

    /// Bind `pipeline` unless it is already what this bind point has bound.
    pub(super) fn bind_pipeline(
        &mut self,
        bind_point: vk::PipelineBindPoint,
        pipeline: vk::Pipeline,
    ) {
        let bound = &mut self.bound[bind_point_slot(bind_point)];
        if bound.pipeline == pipeline {
            return;
        }
        bound.pipeline = pipeline;
        let command = self.command();
        // SAFETY: recording into this command buffer.
        unsafe {
            command
                .gpu
                .device
                .cmd_bind_pipeline(command.command_buffer, bind_point, pipeline)
        };
    }

    /// A full barrier: everything recorded before it completes, and its
    /// writes are visible, before anything after it runs. It closes compute
    /// encoders, which are not tracked by what they touch, and render passes
    /// and blit encoders which wrote more than tracked images; see
    /// [`hazards`](super::hazards) for those which did not.
    ///
    /// A second barrier with no work recorded since the first orders
    /// nothing more and is skipped.
    pub(super) fn barrier(&self) {
        if self.ordered.replace(Ordered::All) == Ordered::All {
            return;
        }
        let command = self.command();
        let memory = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
        // SAFETY: recording into this command buffer.
        unsafe {
            command.gpu.device.cmd_pipeline_barrier(
                command.command_buffer,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[memory],
                &[],
                &[],
            )
        };
        command.hazards.clear();
        count_barrier();
    }

    /// The pipeline variant a draw of `primitive` uses, and the state it
    /// sets per draw.
    fn choose_variant(
        &mut self,
        state: &RenderPipeline,
        primitive: u64,
    ) -> Option<(vk::Pipeline, RenderDynamicState)> {
        let viewport_count = self.viewports.count();
        if !self.variant_stale
            && let Some((_, cached, pipeline, dynamic)) = self.render_variant
            && cached.topology == primitive
            && cached.viewport_count == viewport_count
        {
            return Some((pipeline, dynamic));
        }
        let depth = if self.depth_state.is_null() {
            DepthStencilState::default()
        } else {
            // SAFETY: only a depth/stencil state of this crate's is bound.
            *unsafe { object::body::<DepthStencilState>(self.depth_state) }
        };
        let key = RenderVariantKey {
            topology: primitive,
            viewport_count,
            cull_mode: self.cull_mode,
            winding: self.winding,
            fill_mode: self.fill_mode,
            depth_clip: self.depth_clip,
            depth: DepthStencilKey::from(&depth),
            resolve_mask: self.resolve_mask,
            depth_resolve: self.depth_resolve,
        };
        let (pipeline, wanted) = match self.render_variant {
            Some((object, cached, pipeline, dynamic))
                if object == self.render_pipeline && cached == key =>
            {
                (pipeline, dynamic)
            }
            _ => match state.variant(&state.pipeline_key(&key)) {
                Ok(pipeline) => {
                    let dynamic = state.dynamic_state(&key);
                    self.render_variant = Some((self.render_pipeline, key, pipeline, dynamic));
                    (pipeline, dynamic)
                }
                Err(reason) => {
                    gpu::trace(format!("render pipeline creation failed: {reason}"));
                    return None;
                }
            },
        };
        self.variant_stale = false;
        Some((pipeline, wanted))
    }

    /// Bind the pipeline variant and the resources one draw needs.
    pub(super) fn prepare_draw(
        &mut self,
        primitive: u64,
        base_instance: u64,
    ) -> Option<(&'static ash::Device, vk::CommandBuffer)> {
        if self.kind != Kind::Render || self.render_pipeline.is_null() || !self.in_render_pass {
            return None;
        }
        // SAFETY: only a render pipeline state of this crate's is ever bound.
        let state = unsafe { object::body::<RenderPipeline>(self.render_pipeline) };
        self.writes_elsewhere |= state.writes_resources;
        if !state.supports_base_instance(base_instance) {
            gpu::trace_once(
                "a draw with a vertex step rate greater than one and a non-zero base instance is unsupported by this Vulkan device",
            );
            return None;
        }
        let (pipeline, wanted) = self.choose_variant(state, primitive)?;

        self.bind_pipeline(vk::PipelineBindPoint::GRAPHICS, pipeline);
        let command = self.command();
        let device = &command.gpu.device;
        let vk_command = command.command_buffer;
        self.viewports.record(device, vk_command);
        if command.gpu.dynamic_render_state && self.render_dynamic != Some(wanted) {
            wanted.record(command.gpu, vk_command, self.render_dynamic.as_ref());
            self.render_dynamic = Some(wanted);
        }

        // Vertex streams are the buffer indices the vertex descriptor claims;
        // every other bound buffer is a descriptor resource. The buffers were
        // retained when they were bound.
        for stream in &state.vertex_streams {
            let bound = self.buffers[VERTEX][*stream as usize % SLOTS];
            if bound.buffer == vk::Buffer::null() {
                continue;
            }
            let binding = (bound.buffer, bound.offset.min(bound.end));
            let Some(current) = self.vertex_buffers.get_mut(*stream as usize) else {
                continue;
            };
            if *current == binding {
                continue;
            }
            *current = binding;
            // SAFETY: recording into this command buffer.
            unsafe {
                device.cmd_bind_vertex_buffers(vk_command, *stream, &[binding.0], &[binding.1])
            };
        }
        if !self.bind_resources(
            &state.resources,
            &state.inline_samplers,
            &state.layouts,
            vk::PipelineBindPoint::GRAPHICS,
        ) {
            return None;
        }
        if !self.ensure_pass() {
            return None;
        }
        gpu::milestone("draw");
        stats::count(Counter::Draws);
        Some((device, vk_command))
    }
}
