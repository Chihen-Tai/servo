/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex, RwLock};

use euclid::default::Size2D;
use layout_api::MediaFrame;
use media::{GLPlayerMsg, GLPlayerMsgForward, WindowGLContext};
use paint_api::{CrossProcessPaintApi, ImageUpdate, SerializableImageData};
use pixels::RasterImage;
use servo_base::generic_channel::{GenericCallback, GenericSharedMemory};
use servo_base::id::WebViewId;
use servo_media::player::video::{VideoFrame, VideoFrameRenderer};
use webrender_api::{
    ExternalImageData, ExternalImageId, ExternalImageType, ImageBufferKind, ImageDescriptor,
    ImageDescriptorFlags, ImageFormat, ImageKey,
};

/// The frame WebRender may be reading. A frame that arrives while WebRender holds the
/// current one waits in `next` until it is unlocked, so the texture stays valid and the
/// newest frame is shown next.
#[derive(MallocSizeOf)]
pub(crate) struct FrameHolder {
    locked: bool,
    frame: VideoFrame,
    next: Option<VideoFrame>,
}

impl FrameHolder {
    fn new(frame: VideoFrame) -> FrameHolder {
        FrameHolder {
            locked: false,
            frame,
            next: None,
        }
    }

    fn lock(&mut self) -> (u32, Size2D<i32>, usize) {
        self.locked = true;
        (
            self.frame.get_texture_id(),
            Size2D::new(self.frame.get_width(), self.frame.get_height()),
            0,
        )
    }

    fn unlock(&mut self) {
        self.locked = false;
        if let Some(next) = self.next.take() {
            self.frame = next;
        }
    }

    fn set(&mut self, new_frame: VideoFrame) {
        if self.locked {
            self.next = Some(new_frame);
        } else {
            self.frame = new_frame;
        }
    }

    pub(crate) fn get_frame(&self) -> VideoFrame {
        self.next.as_ref().unwrap_or(&self.frame).clone()
    }
}

type SharedFrameHolder = Arc<Mutex<Option<FrameHolder>>>;

#[derive(MallocSizeOf)]
pub(crate) struct MediaFrameRenderer {
    webview_id: WebViewId,
    player_id: Option<usize>,
    #[conditional_malloc_size_of]
    glplayer_id: Arc<RwLock<Option<u64>>>,
    paint_api: CrossProcessPaintApi,
    player_context: WindowGLContext,
    current_frame: Option<MediaFrame>,
    old_frame: Option<ImageKey>,
    very_old_frame: Option<ImageKey>,
    /// Shared with the GL player thread's lock requests, which are answered without the
    /// script thread: WebRender blocks on them while compositing.
    #[conditional_malloc_size_of]
    current_frame_holder: SharedFrameHolder,
    /// <https://html.spec.whatwg.org/multipage/#poster-frame>
    poster_frame: Option<MediaFrame>,
}

impl MediaFrameRenderer {
    pub(crate) fn new(
        webview_id: WebViewId,
        paint_api: CrossProcessPaintApi,
        player_context: WindowGLContext,
    ) -> Self {
        Self {
            webview_id,
            player_id: None,
            glplayer_id: Arc::new(RwLock::new(None)),
            paint_api,
            player_context,
            current_frame: None,
            old_frame: None,
            very_old_frame: None,
            current_frame_holder: Default::default(),
            poster_frame: None,
        }
    }

    pub(crate) fn current_frame(&self) -> Option<MediaFrame> {
        self.current_frame
    }

    pub(crate) fn poster_frame(&self) -> Option<MediaFrame> {
        self.poster_frame
    }

    pub(crate) fn current_video_frame(&self) -> Option<VideoFrame> {
        self.current_frame_holder
            .lock()
            .unwrap()
            .as_ref()
            .map(FrameHolder::get_frame)
    }

    pub(crate) fn setup(&mut self, player_id: usize) {
        self.player_id = Some(player_id);
        let glplayer_id = self.glplayer_id.clone();
        let holder = Arc::downgrade(&self.current_frame_holder);
        let callback = GenericCallback::new(move |message| {
            let message = message.unwrap();
            trace!("GLPlayer message {:?}", message);
            match message {
                GLPlayerMsgForward::Lock(sender) => {
                    // WebRender waits for an answer, so it always gets one.
                    let frame = holder
                        .upgrade()
                        .and_then(|holder| holder.lock().unwrap().as_mut().map(FrameHolder::lock));
                    let _ = sender.send(frame.unwrap_or((0, Size2D::zero(), 0)));
                },
                GLPlayerMsgForward::Unlock() => {
                    if let Some(holder) = holder.upgrade() &&
                        let Some(holder) = holder.lock().unwrap().as_mut()
                    {
                        holder.unlock();
                    }
                },
                GLPlayerMsgForward::PlayerId(id) => {
                    let mut glplayer_id = glplayer_id.write().unwrap();
                    if let Some(already_set_id) = *glplayer_id {
                        error!(
                            "Player id already set to {already_set_id} will be replaced with {id}"
                        );
                    }
                    *glplayer_id = Some(id);
                },
            }
        })
        .expect("Could not create callback");

        if let Some(glplayer_thread_sender) = &self.player_context.glplayer_thread_sender {
            glplayer_thread_sender
                .send(GLPlayerMsg::RegisterPlayer(callback))
                .unwrap();
        }
    }

    pub(crate) fn reset(&mut self) {
        self.player_id = None;

        if let Some(glplayer_id) = self.glplayer_id.write().unwrap().take() {
            self.player_context
                .send(GLPlayerMsg::UnregisterPlayer(glplayer_id));
        }

        *self.current_frame_holder.lock().unwrap() = None;

        let mut updates = smallvec::smallvec![];

        if let Some(current_frame) = self.current_frame.take() {
            updates.push(ImageUpdate::DeleteImage(current_frame.image_key));
        }

        if let Some(old_image_key) = self.old_frame.take() {
            updates.push(ImageUpdate::DeleteImage(old_image_key));
        }

        if let Some(very_old_image_key) = self.very_old_frame.take() {
            updates.push(ImageUpdate::DeleteImage(very_old_image_key));
        }

        if !updates.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), updates);
        }
    }

    pub(crate) fn set_poster_frame(&mut self, image: Option<Arc<RasterImage>>) {
        self.poster_frame = image.and_then(|image| {
            image.id.map(|image_key| MediaFrame {
                image_key,
                width: image.metadata.width as i32,
                height: image.metadata.height as i32,
            })
        });
    }
}

impl Drop for MediaFrameRenderer {
    fn drop(&mut self) {
        self.reset();
    }
}

impl MediaFrameRenderer {
    fn image_data(&self, frame: &VideoFrame) -> SerializableImageData {
        match *self.glplayer_id.read().unwrap() {
            Some(glplayer_id) if frame.is_gl_texture() => {
                let texture_target = if frame.is_external_oes() {
                    ImageBufferKind::TextureExternal
                } else {
                    ImageBufferKind::Texture2D
                };
                SerializableImageData::External(ExternalImageData {
                    id: ExternalImageId(glplayer_id),
                    channel_index: 0,
                    image_type: ExternalImageType::TextureHandle(texture_target),
                    normalized_uvs: false,
                })
            },
            _ => SerializableImageData::Raw(GenericSharedMemory::from_arc_vec(frame.get_data())),
        }
    }

    fn set_frame(&self, frame: VideoFrame) {
        let mut holder = self.current_frame_holder.lock().unwrap();
        match holder.as_mut() {
            Some(holder) => holder.set(frame),
            None => *holder = Some(FrameHolder::new(frame)),
        }
    }
}

impl VideoFrameRenderer for MediaFrameRenderer {
    fn render(&mut self, frame: VideoFrame) {
        if self.player_id.is_none() ||
            (frame.is_gl_texture() && self.glplayer_id.read().unwrap().is_none())
        {
            return;
        }

        let mut updates = smallvec::smallvec![];

        if let Some(old_image_key) =
            std::mem::replace(&mut self.very_old_frame, self.old_frame.take())
        {
            updates.push(ImageUpdate::DeleteImage(old_image_key));
        }

        let descriptor = ImageDescriptor::new(
            frame.get_width(),
            frame.get_height(),
            ImageFormat::BGRA8,
            ImageDescriptorFlags::empty(),
        );
        let image_data = self.image_data(&frame);

        match self.current_frame {
            Some(ref current_frame)
                if current_frame.width == frame.get_width() &&
                    current_frame.height == frame.get_height() =>
            {
                // Updating an external image too makes WebRender composite the new frame.
                updates.push(ImageUpdate::UpdateImage(
                    current_frame.image_key,
                    descriptor,
                    image_data,
                    None,
                ));
                self.set_frame(frame);

                if let Some(old_image_key) = self.old_frame.take() {
                    updates.push(ImageUpdate::DeleteImage(old_image_key));
                }
            },
            _ => {
                let Some(image_key) = self.paint_api.generate_image_key_blocking(self.webview_id)
                else {
                    return;
                };
                if let Some(old_frame) = self.current_frame.replace(MediaFrame {
                    image_key,
                    width: frame.get_width(),
                    height: frame.get_height(),
                }) {
                    self.old_frame = Some(old_frame.image_key);
                }
                self.set_frame(frame);
                updates.push(ImageUpdate::AddImage(
                    image_key, descriptor, image_data, false,
                ));
            },
        }
        self.paint_api
            .update_images(self.webview_id.into(), updates);
    }
}
