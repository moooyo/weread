use super::*;
use crate::book_assets::ChapterManifest;
use crate::reader::layout_budget::{LayoutLease, LayoutVec};
use crate::reader::{AdmittedLayout, IMAGE_CAPTION_HEIGHT, InlineImage, Layout, LayoutBudget};
use anyhow::{Context, ensure};

const PLACEHOLDER_WIDTH: f32 = 480.0;
const PLACEHOLDER_HEIGHT: f32 = 240.0;

pub(super) struct ReaderImageSnapshot {
    manifest: ChapterManifest,
    paths: Vec<Option<PathBuf>>,
    verified: bool,
    _layout: LayoutLease,
}

pub(super) enum PrerenderImageScene {
    Ready {
        rows: ModelRc<ReaderImage>,
        hardware_y4_regions: Vec<crate::platform::ImageRegion>,
    },
    Preparing,
    Unavailable,
}

impl App {
    /// One aligned operation-local verification result. No payload or verified
    /// path is retained in App after its caller finishes this operation.
    pub(super) fn reader_image_snapshot(&self) -> Result<Option<ReaderImageSnapshot>> {
        self.reader_image_snapshot_for(
            &self.reader.book_id,
            self.reader.chapter_index,
            &LayoutBudget::default(),
        )
    }

    pub(super) fn reader_image_snapshot_for(
        &self,
        book_id: &str,
        chapter_index: u32,
        budget: &LayoutBudget,
    ) -> Result<Option<ReaderImageSnapshot>> {
        self.reader_image_snapshot_for_ids(book_id, chapter_index, None, budget)
    }

    fn reader_image_snapshot_for_ids(
        &self,
        book_id: &str,
        chapter_index: u32,
        only_ids: Option<&[&str]>,
        budget: &LayoutBudget,
    ) -> Result<Option<ReaderImageSnapshot>> {
        let Some(uid) = self.store.chapter_uid(book_id, chapter_index)? else {
            return Ok(None);
        };
        let book_assets = self.book_assets()?;
        let manifest = match book_assets.chapter(&self.store, book_id, &uid) {
            Ok(Some(manifest)) => manifest,
            Ok(None) => return Ok(None),
            Err(error) if reader_image_capacity(&error) => return Err(error),
            // Keep the existing optional-picture behavior for an unreadable
            // historical manifest. Capacity refusal is never a missing image.
            Err(_) => return Ok(None),
        };
        let path_bytes = manifest
            .images
            .len()
            .checked_mul(std::mem::size_of::<Option<PathBuf>>())
            .ok_or(crate::reader::LayoutLimitError {
                kind: crate::reader::LayoutLimitKind::Metadata,
                used: 0,
                requested: usize::MAX,
                limit: crate::reader::layout_budget::DEFAULT_LAYOUT_METADATA_BYTES,
            })?;
        let layout = budget.copy_storage(path_bytes)?;
        let (paths, verified) = if let Some(ids) = only_ids {
            let mut selected_indices = Vec::with_capacity(ids.len());
            let mut selected_images = Vec::with_capacity(ids.len());
            for (index, image) in manifest.images.iter().enumerate() {
                if image.anchor.is_some() && ids.contains(&image.id.as_str()) {
                    selected_indices.push(index);
                    selected_images.push(image.clone());
                }
            }
            if selected_images.is_empty() {
                (vec![None; manifest.images.len()], true)
            } else {
                match book_assets.image_paths(&selected_images) {
                    Ok(found) if found.len() == selected_images.len() => {
                        let mut full = vec![None; manifest.images.len()];
                        for (index, path) in selected_indices.into_iter().zip(found) {
                            full[index] = path;
                        }
                        (full, true)
                    }
                    Ok(_) => (vec![None; manifest.images.len()], false),
                    Err(error) if reader_image_capacity(&error) => return Err(error),
                    Err(error) => {
                        crate::diagnostic!("Reader image verification unavailable: {error:#}");
                        (vec![None; manifest.images.len()], false)
                    }
                }
            }
        } else {
            match book_assets.image_paths(&manifest.images) {
                Ok(paths) if paths.len() == manifest.images.len() => (paths, true),
                Ok(_) => (vec![None; manifest.images.len()], false),
                Err(error) if reader_image_capacity(&error) => return Err(error),
                Err(error) => {
                    crate::diagnostic!("Reader image verification unavailable: {error:#}");
                    (vec![None; manifest.images.len()], false)
                }
            }
        };
        Ok(Some(ReaderImageSnapshot {
            manifest,
            paths,
            verified,
            _layout: layout,
        }))
    }

    /// Resolve only image occurrences whose position is known in the canonical text.
    #[cfg(test)]
    pub(super) fn reader_inline_images(
        &self,
        layout: &Layout,
        snapshot: Option<&ReaderImageSnapshot>,
    ) -> Result<Vec<InlineImage>> {
        Ok(self
            .reader_inline_images_for(
                &self.reader.body,
                layout,
                snapshot,
                &LayoutBudget::default(),
            )?
            .into_parts()
            .0)
    }

    pub(super) fn reader_inline_images_for(
        &self,
        body: &str,
        layout: &Layout,
        snapshot: Option<&ReaderImageSnapshot>,
        budget: &LayoutBudget,
    ) -> Result<AdmittedLayout<Vec<InlineImage>>> {
        let mut output = LayoutVec::new(budget);
        let Some(snapshot) = snapshot else {
            let (images, owner) = output.into_parts();
            return Ok(AdmittedLayout::new(images, owner));
        };
        budget.work(body.len())?;
        let length =
            u32::try_from(body.chars().count()).map_err(|_| crate::reader::LayoutLimitError {
                kind: crate::reader::LayoutLimitKind::Anchors,
                used: 0,
                requested: usize::MAX,
                limit: u32::MAX as usize,
            })?;
        let mut identities = std::collections::HashSet::new();
        for (index, image) in snapshot.manifest.images.iter().enumerate() {
            let Some(anchor) = image.anchor.filter(|anchor| *anchor <= length) else {
                continue;
            };
            if image.id.is_empty() {
                continue;
            }
            budget.work(image.id.len())?;
            if !identities.insert(image.id.as_str()) {
                continue;
            }
            output.reserve_one()?;
            let (id, owner) = budget.copy(&image.id)?;
            let cached = snapshot.paths[index].is_some();
            let (width, height) =
                intrinsic_geometry(image.width, image.height, cached, layout.width);
            output.push_owned(
                InlineImage {
                    id,
                    anchor,
                    width,
                    height,
                },
                owner,
            )?;
        }
        let buffer = output.buffer_bytes();
        let (images, owner) = output.into_parts();
        Ok(AdmittedLayout::from_vec(images, owner, buffer))
    }

    /// Read rendered image geometry from the same paginator that owns text anchors.
    pub(super) fn render_reader_images(&mut self) -> Result<()> {
        if self.ui.upgrade().is_none() {
            return Ok(());
        }
        let budget = LayoutBudget::default();
        let _old = budget.hold(self.retained_layout_metadata()?)?;
        let images = self.prepare_reader_image_rows(&budget)?;
        self.publish_reader_images(images)
    }

    pub(super) fn prepare_reader_image_rows(
        &self,
        budget: &LayoutBudget,
    ) -> Result<super::image_processing::PreparedReaderImages> {
        let page = self
            .reader
            .paginator
            .as_ref()
            .map(|page| page.current_page());
        let count = page.map_or(0, |page| page.images.len());
        let (requested, mut effective) = self.image_processing_choices();
        let (viewport, scale) = self.image_viewport();
        super::image_raster::validate_viewport(viewport)?;
        if count == 0 {
            self.cancel_current_image_preparation();
            let rows = self.admitted_view_model(LayoutVec::with_capacity(budget, 0)?, budget)?;
            return self.prepared_reader_scene(
                rows.clone(),
                rows,
                requested,
                effective,
                Vec::new(),
                String::new(),
                budget,
            );
        }
        let page_ids = page
            .into_iter()
            .flat_map(|page| page.images.iter().map(|placed| placed.id.as_str()))
            .collect::<Vec<_>>();
        let snapshot = self.reader_image_snapshot_for_ids(
            &self.reader.book_id,
            self.reader.chapter_index,
            Some(&page_ids),
            budget,
        )?;
        let fields = page
            .into_iter()
            .flat_map(|page| page.images.iter())
            .filter_map(|placed| {
                snapshot
                    .as_ref()?
                    .manifest
                    .images
                    .iter()
                    .find(|image| image.id == placed.id && image.anchor.is_some())
            })
            .flat_map(|image| [image.id.as_str(), image.caption.as_str()]);
        self.preflight_view_fields::<ReaderImage>(budget, count, fields, 0)?;
        let mut images = LayoutVec::with_capacity(budget, count)?;
        let hardware = effective == crate::preferences::ImageDithering::Hardware;
        let mut fallback = LayoutVec::with_capacity(budget, if hardware { count } else { 0 })?;
        let mut regions = Vec::new();
        let mut clean = true;
        let mut identity = super::image_processing::SceneIdentityHasher::new();
        identity.update((self.reader.book_id.len() as u64).to_be_bytes());
        identity.update(self.reader.book_id.as_bytes());
        identity.update(self.reader.chapter_index.to_be_bytes());
        identity.update(self.jobs.account_epoch().to_be_bytes());
        identity.update(viewport.0.to_be_bytes());
        identity.update(viewport.1.to_be_bytes());
        identity.update(scale.to_bits().to_be_bytes());
        identity.update(requested.as_str().as_bytes());
        identity.update(
            self.reader
                .paginator
                .as_ref()
                .map_or(0, |paginator| paginator.current_index())
                .to_be_bytes(),
        );
        let Some(snapshot) = snapshot else {
            self.cancel_current_image_preparation();
            let rows = self.admitted_view_model(images, budget)?;
            return self.prepared_reader_scene(
                rows.clone(),
                rows,
                requested,
                effective,
                regions,
                String::new(),
                budget,
            );
        };
        identity.update(snapshot.manifest.chapter_uid.as_bytes());
        identity.update(snapshot.manifest.text_sha256.as_bytes());
        let request_metadata = snapshot.paths.iter().flatten().try_fold(
            count
                .checked_mul(
                    std::mem::size_of::<super::image_raster::PictureRequest>()
                        + std::mem::size_of::<super::image_raster::PreparedPixels>(),
                )
                .context("Reader image request metadata overflow")?,
            |used, path| {
                used.checked_add(path.capacity())
                    .context("Reader image path overflow")
            },
        )?;
        budget.preflight(request_metadata, 0)?;
        let mut requests = Vec::with_capacity(count);
        if let Some(page) = page {
            for placed in &page.images {
                let Some((index, image)) = snapshot
                    .manifest
                    .images
                    .iter()
                    .enumerate()
                    .find(|(_, image)| image.id == placed.id && image.anchor.is_some())
                else {
                    continue;
                };
                if !valid_placement(placed.y, placed.width, placed.height) {
                    continue;
                }
                let row = ReaderImage {
                    y: placed.y,
                    width: placed.width,
                    height: placed.height,
                    ..Default::default()
                };
                let (frame, clip) = self.reader_image_box(&row);
                identity.update((image.id.len() as u64).to_be_bytes());
                identity.update(image.id.as_bytes());
                identity.update(image.asset_id.as_deref().unwrap_or("").as_bytes());
                for value in [
                    frame.0, frame.1, frame.2, frame.3, clip.0, clip.1, clip.2, clip.3,
                ] {
                    identity.update(value.to_bits().to_be_bytes());
                }
                if let Some(path) = snapshot.paths[index].as_ref() {
                    let target = (
                        (frame.2 * scale).round().max(1.0) as u32,
                        (frame.3 * scale).round().max(1.0) as u32,
                    );
                    let encoded_path = path.as_os_str().as_encoded_bytes();
                    budget.work(encoded_path.len())?;
                    identity.update((encoded_path.len() as u64).to_be_bytes());
                    identity.update(encoded_path);
                    requests.push(super::image_raster::PictureRequest {
                        path: path.clone(),
                        frame: target,
                        fit: super::image_raster::PictureFit::Contain,
                        method: requested,
                    });
                } else {
                    identity.update(0_u64.to_be_bytes());
                }
            }
        }
        let identity = identity.finish();
        let request_count = requests.len();
        let prepared =
            self.request_image_scene_pixels(identity.clone(), viewport, requests, budget)?;
        ensure!(
            prepared
                .as_ref()
                .is_none_or(|pictures| pictures.len() == request_count),
            "Reader image preparation result is not aligned"
        );
        let mut prepared_index = 0;
        if let Some(page) = self
            .reader
            .paginator
            .as_ref()
            .map(|paginator| paginator.current_page())
        {
            for placed in &page.images {
                let Some((index, image)) = snapshot
                    .manifest
                    .images
                    .iter()
                    .enumerate()
                    .find(|(_, image)| image.id == placed.id && image.anchor.is_some())
                else {
                    continue;
                };
                if !valid_placement(placed.y, placed.width, placed.height) {
                    continue;
                }
                let mut row = ReaderImage {
                    y: placed.y,
                    width: placed.width,
                    height: placed.height,
                    ..Default::default()
                };
                let (frame, clip) = self.reader_image_box(&row);
                let picture = if snapshot.paths[index].is_some() {
                    let picture = prepared
                        .as_ref()
                        .and_then(|pictures| pictures.get(prepared_index))
                        .cloned()
                        .map(super::image_raster::PreparedPixels::into_picture);
                    prepared_index += 1;
                    picture
                } else {
                    None
                };
                let mut fallback_picture = slint::Image::default();
                if let Some(picture) = picture {
                    row.loaded = true;
                    row.picture = picture.primary;
                    fallback_picture = picture.software;
                    if hardware {
                        let ratio = (frame.2 / f64::from(picture.dimensions.0))
                            .min(frame.3 / f64::from(picture.dimensions.1));
                        let width = f64::from(picture.dimensions.0) * ratio;
                        let height = f64::from(picture.dimensions.1) * ratio;
                        let actual = (
                            frame.0 + (frame.2 - width) / 2.0,
                            frame.1 + (frame.3 - height) / 2.0,
                            width,
                            height,
                        );
                        if let Some(region) =
                            super::image_processing::clean_region(actual, clip, scale)
                        {
                            budget.preflight(
                                (regions.len() + 1)
                                    * std::mem::size_of::<crate::platform::ImageRegion>(),
                                0,
                            )?;
                            regions.push(region);
                        } else {
                            clean = false;
                        }
                    }
                }
                row.preparing =
                    !row.loaded && snapshot.paths[index].is_some() && self.image_preparation_busy();
                let (id, mut owner) = self.admitted_shared_string(&image.id, budget)?;
                let (caption, next) = self.admitted_shared_string(&image.caption, budget)?;
                owner.merge(next);
                row.id = id;
                row.caption = caption;
                if hardware {
                    let mut software = row.clone();
                    software.picture = fallback_picture;
                    let shared = budget.copy_storage(row.id.len() + row.caption.len() + 2)?;
                    fallback.push_owned(software, shared)?;
                }
                images.push_owned(row, owner)?;
            }
        }
        let primary = self.admitted_view_model(images, budget)?;
        let software = if hardware {
            self.admitted_view_model(fallback, budget)?
        } else {
            primary.clone()
        };
        let primary = if hardware && !clean {
            effective = crate::preferences::ImageDithering::Software;
            regions.clear();
            software.clone()
        } else {
            primary
        };
        self.prepared_reader_scene(
            primary, software, requested, effective, regions, identity, budget,
        )
    }

    /// Build or asynchronously pre-decode the image rows for an adjacent reader
    /// page so Stage 1 eliminates the placeholder frame and Stage 2 can render
    /// the illustration page offscreen via `ReaderPrerenderWindow`.
    pub(super) fn prepare_adjacent_reader_page_images_for_prerender(
        &self,
        book_id: &str,
        chapter_index: u32,
        page_index: usize,
        placed_images: &[crate::reader::PlacedImage],
        budget: &LayoutBudget,
    ) -> Result<PrerenderImageScene> {
        if placed_images.is_empty() {
            return Ok(PrerenderImageScene::Ready {
                rows: ModelRc::default(),
                hardware_y4_regions: Vec::new(),
            });
        }
        let page_ids = placed_images
            .iter()
            .map(|placed| placed.id.as_str())
            .collect::<Vec<_>>();
        let Some(snapshot) = self.reader_image_snapshot_for_ids(
            book_id,
            chapter_index,
            Some(&page_ids),
            budget,
        )?
        else {
            return Ok(PrerenderImageScene::Unavailable);
        };
        let (requested, effective) = self.image_processing_choices();
        let hardware = effective == crate::preferences::ImageDithering::Hardware;
        let (viewport, scale) = self.image_viewport();
        super::image_raster::validate_viewport(viewport)?;
        let show_heading = page_index == 0;

        let mut identity = super::image_processing::SceneIdentityHasher::new();
        identity.update((book_id.len() as u64).to_be_bytes());
        identity.update(book_id.as_bytes());
        identity.update(chapter_index.to_be_bytes());
        identity.update(self.jobs.account_epoch().to_be_bytes());
        identity.update(viewport.0.to_be_bytes());
        identity.update(viewport.1.to_be_bytes());
        identity.update(scale.to_bits().to_be_bytes());
        identity.update(requested.as_str().as_bytes());
        identity.update(page_index.to_be_bytes());
        identity.update(snapshot.manifest.chapter_uid.as_bytes());
        identity.update(snapshot.manifest.text_sha256.as_bytes());

        let mut requests = Vec::with_capacity(placed_images.len());
        let mut valid_entries = Vec::with_capacity(placed_images.len());
        for placed in placed_images {
            let Some((index, image)) = snapshot
                .manifest
                .images
                .iter()
                .enumerate()
                .find(|(_, image)| image.id == placed.id && image.anchor.is_some())
            else {
                continue;
            };
            if !valid_placement(placed.y, placed.width, placed.height) {
                continue;
            }
            // Only prerender when every placed image on the target page is
            // locally cached; undownloaded placeholders stay on Route A.
            let Some(path) = snapshot.paths[index].as_ref() else {
                return Ok(PrerenderImageScene::Unavailable);
            };
            let row = ReaderImage {
                y: placed.y,
                width: placed.width,
                height: placed.height,
                ..Default::default()
            };
            let (frame, clip) = self.reader_image_box_for_heading(&row, show_heading);
            identity.update((image.id.len() as u64).to_be_bytes());
            identity.update(image.id.as_bytes());
            identity.update(image.asset_id.as_deref().unwrap_or("").as_bytes());
            for value in [
                frame.0, frame.1, frame.2, frame.3, clip.0, clip.1, clip.2, clip.3,
            ] {
                identity.update(value.to_bits().to_be_bytes());
            }
            let target = (
                (frame.2 * scale).round().max(1.0) as u32,
                (frame.3 * scale).round().max(1.0) as u32,
            );
            let encoded_path = path.as_os_str().as_encoded_bytes();
            budget.work(encoded_path.len())?;
            identity.update((encoded_path.len() as u64).to_be_bytes());
            identity.update(encoded_path);
            requests.push(super::image_raster::PictureRequest {
                path: path.clone(),
                frame: target,
                fit: super::image_raster::PictureFit::Contain,
                method: requested,
            });
            valid_entries.push((placed, image, frame, clip));
        }

        if valid_entries.is_empty() {
            return Ok(PrerenderImageScene::Ready {
                rows: ModelRc::default(),
                hardware_y4_regions: Vec::new(),
            });
        }

        let identity = identity.finish();
        let Some(prepared) = self.prepared_image_scene_for_key(&identity) else {
            // Stage 1: kick off background pre-decode without redrawing current page.
            let _ = self.prefetch_image_scene_pixels(identity, viewport, requests, budget)?;
            return Ok(PrerenderImageScene::Preparing);
        };
        if prepared.len() != valid_entries.len() {
            return Ok(PrerenderImageScene::Unavailable);
        }

        let mut primary_rows = Vec::with_capacity(valid_entries.len());
        let mut software_rows = Vec::with_capacity(if hardware { valid_entries.len() } else { 0 });
        let mut regions = Vec::new();
        let mut clean = true;

        for (index, (placed, image, frame, clip)) in valid_entries.into_iter().enumerate() {
            let picture = prepared[index].clone().into_picture();
            let row = ReaderImage {
                y: placed.y,
                width: placed.width,
                height: placed.height,
                loaded: true,
                preparing: false,
                picture: picture.primary,
                id: image.id.clone().into(),
                caption: image.caption.clone().into(),
            };
            if hardware {
                let ratio = (frame.2 / f64::from(picture.dimensions.0))
                    .min(frame.3 / f64::from(picture.dimensions.1));
                let width = f64::from(picture.dimensions.0) * ratio;
                let height = f64::from(picture.dimensions.1) * ratio;
                let actual = (
                    frame.0 + (frame.2 - width) / 2.0,
                    frame.1 + (frame.3 - height) / 2.0,
                    width,
                    height,
                );
                if let Some(region) = super::image_processing::clean_region(actual, clip, scale) {
                    regions.push(region);
                } else {
                    clean = false;
                }
                let mut sw = row.clone();
                sw.picture = picture.software;
                software_rows.push(sw);
            }
            primary_rows.push(row);
        }

        let use_hardware = hardware && clean && self.platform.hardware_y4_available();
        let chosen = if hardware && !use_hardware {
            regions.clear();
            software_rows
        } else {
            primary_rows
        };
        Ok(PrerenderImageScene::Ready {
            rows: ModelRc::new(slint::VecModel::from(chosen)),
            hardware_y4_regions: regions,
        })
    }

    pub(super) fn load_reader_image(&mut self, id: &str) -> Result<()> {
        let Some(snapshot) = self.reader_image_snapshot_for_ids(
            &self.reader.book_id,
            self.reader.chapter_index,
            Some(&[id]),
            &LayoutBudget::default(),
        )?
        else {
            return Ok(());
        };
        if !snapshot.verified {
            self.show_toast("api_error");
            return Ok(());
        }
        let Some((index, _)) = snapshot
            .manifest
            .images
            .iter()
            .enumerate()
            .find(|(_, image)| image.id == id && image.anchor.is_some())
        else {
            return Ok(());
        };
        if snapshot.paths[index].is_some() {
            // A cached image can now have an unloaded row while its final
            // pixels are being prepared. A tap does not require a new download.
            if self.image_preparation_busy() {
                return Ok(());
            }
            self.show_toast("operation_failed");
            return Ok(());
        }
        if self.demo {
            self.show_toast("demo_notice");
            return Ok(());
        }
        if self.force_offline || !self.online {
            self.show_toast("network_unavailable");
            return Ok(());
        }
        if !self.jobs.capabilities().chapter_content || !self.jobs.capabilities().chapter_images {
            self.show_toast("web_login_required");
            return Ok(());
        }
        let book_id = self.reader.book_id.clone();
        self.enqueue_download_options(&book_id, vec![self.reader.chapter_index], true)?;
        Ok(())
    }
}

fn reader_image_capacity(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::cache::InventoryLimitExceeded>()
            .is_some()
            || cause
                .downcast_ref::<crate::cache::InventoryUnavailable>()
                .is_some()
            || cause
                .downcast_ref::<crate::cache::VerificationLimitExceeded>()
                .is_some()
            || cause
                .downcast_ref::<crate::cache::VerificationMetadataLimitExceeded>()
                .is_some()
            || cause
                .downcast_ref::<crate::store::StoreInventoryLimit>()
                .is_some()
            || cause
                .downcast_ref::<crate::store::StoreInventoryUnavailable>()
                .is_some()
            || cause
                .downcast_ref::<crate::reader::LayoutLimitError>()
                .is_some()
    })
}

fn intrinsic_geometry(width: u32, height: u32, cached: bool, available_width: f32) -> (f32, f32) {
    if cached && width > 0 && height > 0 {
        (width as f32 / 2.0, height as f32 / 2.0)
    } else {
        // Unknown dimensions use a useful touch target; loading reflows at a text anchor.
        (
            PLACEHOLDER_WIDTH.min(available_width.max(48.0)),
            PLACEHOLDER_HEIGHT,
        )
    }
}

fn valid_placement(y: f32, width: f32, height: f32) -> bool {
    y.is_finite()
        && y >= 0.0
        && width.is_finite()
        && width > 0.0
        && height.is_finite()
        && height > IMAGE_CAPTION_HEIGHT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncached_images_have_a_useful_touch_target_and_cached_pixels_use_device_scale() {
        assert_eq!(intrinsic_geometry(0, 0, false, 568.0), (480.0, 240.0));
        assert_eq!(intrinsic_geometry(0, 0, false, 300.0), (300.0, 240.0));
        assert_eq!(intrinsic_geometry(1860, 2480, true, 568.0), (930.0, 1240.0));
        assert_eq!(intrinsic_geometry(0, 2480, true, 568.0), (480.0, 240.0));
    }

    #[test]
    fn invalid_or_empty_image_slots_are_never_sent_to_the_renderer() {
        assert!(valid_placement(0.0, 240.0, 144.0));
        assert!(!valid_placement(-1.0, 240.0, 144.0));
        assert!(!valid_placement(0.0, f32::NAN, 144.0));
        assert!(!valid_placement(0.0, 240.0, IMAGE_CAPTION_HEIGHT));
    }
}
