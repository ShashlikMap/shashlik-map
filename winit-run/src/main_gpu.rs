use crate::{Action, Feature, PanState, Scale, ShashlikUI, SlintMapEvent};
use map::feature_processor::ShashlikFeatureProcessor;
use map::route::RouteCosting;
use map::tiles::default_tiles_provider::DefaultTilesProvider;
use map::tiles::maptiler::maptiler_tile_store::MaptilerTileStore;
use map::{MapConfig, ShashlikMap, DEFAULT_FONT_DATA};
use native_dialog::DialogBuilder;
use renderer_common::{PreviewType, TilesType, feature_layer_tags};
use renderer_gpu::GpuRenderer;
use renderer_gpu::render_config::RenderConfig;
use renderer_gpu::wgpu_canvas::DefaultWgpuCanvas;
use slint::wgpu_31::wgpu::{Features, Limits};
use slint::wgpu_31::{WGPUConfiguration, WGPUSettings};
use slint::{ComponentHandle, GraphicsAPI, PhysicalSize, RenderingState};
use std::cmp::max;
use std::process::Command;
use std::str::FromStr;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use geo_types::Point;
use log::error;
use wgpu::{Device, Instance};
use url::Url;
use map::tiles::shashlik_v1::ShashlikV1TileStore;
use map::tiles::tiles_provider::TilesProviderStore;

pub fn prepare() {
    let mut wgpu_settings = WGPUSettings::default();
    // fyi, most of hardware supports ASTC today, so no need to dance with BC7
    wgpu_settings.device_required_features = Features::CLEAR_TEXTURE | Features::IMMEDIATES | Features::TEXTURE_COMPRESSION_ASTC;
    wgpu_settings.device_required_limits = Limits::downlevel_defaults();

    // For MESH_SHADER
    #[cfg(target_os = "macos")] {
        wgpu_settings.device_required_features |= Features::EXPERIMENTAL_MESH_SHADER | Features::PASSTHROUGH_SHADERS;
        wgpu_settings.device_experimental_features = unsafe { wgpu::ExperimentalFeatures::enabled() };
        wgpu_settings.device_required_limits = Limits::downlevel_defaults().using_recommended_minimum_mesh_shader_values();
    }

    wgpu_settings.device_required_limits.max_immediate_size = 4;

    slint::BackendSelector::new()
        .require_wgpu_31(WGPUConfiguration::Automatic(wgpu_settings))
        .select()
        .expect("Unable to create Slint backend with WGPU based renderer-gpu");
}

const GENERATE_INSTANCE_REPORT: bool = false;

const OFFLINE_VALHALLA_URL: &'static str = "http://127.0.0.1:8002";

fn is_offline_mode(force_offline: bool) -> bool {
    let is_offline_mode = force_offline || cfg!(target_os = "linux") && !Command::new("iwgetid")
        .arg("-r")
        .output()
        .ok().is_some_and(|output| {
        let ssid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        println!("Active WiFi: {:?}", ssid);
        !ssid.is_empty()
    });
    if is_offline_mode {
        if let Ok(child) = Command::new("./valhalla-japan-rpi4/run.sh").spawn() {
            println!("Valhalla started, pid: {}", child.id());
        } else {
            println!("Failed to start Valhalla server");
        }
    }
    is_offline_mode
}

pub fn launch_internal(ui: &ShashlikUI, force_offline: bool) {
    let is_offline_mode = is_offline_mode(force_offline);
    println!("is_offline_mode = {:?}", is_offline_mode);

    let (slint_map_event_sender, slint_map_event_receiver) = mpsc::channel();

    let mut screen_size = ui.window().size();
    println!("screen size: {:?}", screen_size);
    if screen_size.width == 0 || screen_size.height == 0 {
        screen_size = PhysicalSize::new(2000, 1200);
    }
    ui.set_screen_width(screen_size.width as i32);
    ui.set_screen_height(screen_size.height as i32);

    // the same width/height is not typical for screens, let's use it as round screen sign
    let is_round_screen = screen_size.width == screen_size.height;
    println!("is_round_screen: {}", is_round_screen);

    let low_res = max(screen_size.width, screen_size.height) <= 1024;

    let dpi = if screen_size.height <= 720 { 0.7 } else { 1.0 };
    let texture_width = ui.get_requested_texture_width();
    let texture_height = ui.get_requested_texture_height();
    println!(
        "texture width: {} and height: {}",
        texture_width, texture_height
    );
    let scale_factor = ui.window().scale_factor();
    println!("scale_factor: {}", scale_factor);
    let ui_weak = ui.as_weak();
    let mut shashlik_map = None;

    let mut prev_pinch_scale: Option<Scale> = None;
    let mut prev_pan_state: Option<PanState> = None;
    let mut last_report_time: Instant = Instant::now();
    let mut device_instance: Option<(Device, Instance)> = None;
    ui.window()
        .set_rendering_notifier(move |state, graphics_api: &GraphicsAPI| {
            match state {
                RenderingState::RenderingSetup => match graphics_api {
                    GraphicsAPI::WGPU31 { instance, device, queue , .. } => {
                        let target_texture = device.create_texture(&wgpu::TextureDescriptor {
                            label: None,
                            size: wgpu::Extent3d {
                                width: texture_width as u32,
                                height: texture_height as u32,
                                depth_or_array_layers: 1,
                            },
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                                | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
                            view_formats: &[],
                            texture_binding_view_dimension: None,
                        });

                        if let Some(ui_weak) = ui_weak.upgrade() {
                            // TODO How to get rid of all this clones?
                            let slint_map_event_sender_internal = slint_map_event_sender.clone();
                            ui_weak.on_vert_scroll(move |delta_y| {
                                slint_map_event_sender_internal
                                    .send(SlintMapEvent::VerticalScroll(delta_y / 5.0))
                                    .unwrap();
                            });

                            let slint_map_event_sender_internal = slint_map_event_sender.clone();
                            ui_weak.on_follow_mode(move |enabled| {
                                slint_map_event_sender_internal
                                    .send(SlintMapEvent::FollowMode(enabled))
                                    .unwrap();
                            });

                            let slint_map_event_sender_internal = slint_map_event_sender.clone();
                            ui_weak.on_feature_enabled(move |feature, enabled| {
                                slint_map_event_sender_internal
                                    .send(SlintMapEvent::FeatureEnabled(feature, enabled))
                                    .unwrap();
                            });

                            let slint_map_event_sender_internal = slint_map_event_sender.clone();
                            ui_weak.on_btn_click(move |action, cost_index| {
                                slint_map_event_sender_internal
                                    .send(SlintMapEvent::BtnAction(action, cost_index))
                                    .unwrap()
                            });

                            let slint_map_event_sender_internal = slint_map_event_sender.clone();
                            ui_weak.on_preview_type(move |item| {
                                let item = PreviewType::from_str(item.as_str()).unwrap();
                                slint_map_event_sender_internal
                                    .send(SlintMapEvent::PreviewType(item))
                                    .unwrap();
                            });

                            let slint_map_event_sender_internal = slint_map_event_sender.clone();
                            ui_weak.on_tiles_type(move |item| {
                                let item = TilesType::from_str(item.as_str()).unwrap();
                                slint_map_event_sender_internal
                                    .send(SlintMapEvent::TilesType(item))
                                    .unwrap();
                            });
                        }

                        let canvas = DefaultWgpuCanvas::new(
                            queue.clone(),
                            device.clone(),
                            target_texture,
                        );

                        let default_tile_store: Box<dyn TilesProviderStore> = if is_offline_mode {
                            // ShashlikV1TileStore works only offline at this moment
                            Box::new(ShashlikV1TileStore::new())
                        } else {
                            Box::new(MaptilerTileStore::new())
                        };
                        let tiles_provider = DefaultTilesProvider::new(
                            default_tile_store,
                            ShashlikFeatureProcessor::default(),
                            dpi,
                        );

                        let route_url = is_offline_mode.then(|| Url::parse(OFFLINE_VALHALLA_URL).unwrap());
                        let map_config = MapConfig::new(route_url).with_dpi(dpi);
                        let mut map =
                            pollster::block_on(async {
                                let shadow_tex_size = if low_res {
                                    RenderConfig::HALF_SHADOW_TEX_SIZE
                                } else {
                                    RenderConfig::DEFAULT_SHADOW_TEX_SIZE
                                };
                                let render_config = RenderConfig::new(shadow_tex_size, is_round_screen);
                                let renderer = GpuRenderer::new_with_config(render_config, feature_layer_tags(),
                                                                            Box::new(canvas), &DEFAULT_FONT_DATA).await?;

                                ShashlikMap::new(map_config, renderer, tiles_provider).await
                            }).unwrap();

                        device_instance = Some((device.clone(), instance.clone()));
                        map.resize(texture_width as u32, texture_height as u32);
                        shashlik_map = Some(map);
                    }
                    _ => {}
                },
                RenderingState::BeforeRendering => {
                    if let (Some(shashlik_map), Some(app)) =
                        (shashlik_map.as_mut(), ui_weak.upgrade())
                    {
                        if GENERATE_INSTANCE_REPORT && let Some((_, instance)) = &device_instance
                            && last_report_time.elapsed() >= Duration::from_secs_f32(5.0) {
                            last_report_time = Instant::now();
                            panic!("Generating report was removed!")
                            // println!("instanceReport: {:?}", instance.generate_report());
                        }
                        let curr_pan_state = app.get_current_pan_state();

                        while let Ok(event) = slint_map_event_receiver.try_recv() {
                            match event {
                                SlintMapEvent::VerticalScroll(delta_y) => {
                                    shashlik_map.pitch_delta(delta_y);
                                }
                                SlintMapEvent::FollowMode(enabled) => {
                                    shashlik_map.set_camera_follow_mode(enabled);
                                }
                                SlintMapEvent::BtnAction(action, cost_index) => match action {
                                    Action::DmOffice => {
                                        shashlik_map.set_lon_lat_bearing(
                                            139.74777078320227,
                                            35.62298925839326,
                                            Some(0f32),
                                        );
                                    }
                                    Action::ClearRoute => {
                                        shashlik_map
                                            .clear_routes();
                                    },
                                    Action::Tap => {
                                        shashlik_map.try_change_route_for_screen_point(curr_pan_state.x,
                                                                                        curr_pan_state.y);
                                    },
                                    Action::LongTap => {
                                        let route_costing = match cost_index {
                                            0 => RouteCosting::Auto,
                                            1 => RouteCosting::Pedestrian,
                                            2 => RouteCosting::Motorbike,
                                            _ => panic!("{cost_index} cost index not supported"),
                                        };
                                        shashlik_map.create_route_to_screen_point(curr_pan_state.x,
                                                                                  curr_pan_state.y,
                                                                                  route_costing, None::<fn(Vec<Point>)>);
                                    },

                                    Action::KML => {
                                        let path = DialogBuilder::file()
                                            .set_location("~/Desktop")
                                            .add_filter("KML", ["kml"])
                                            .open_single_file()
                                            .show()
                                            .unwrap();
                                        if let Some(path) = path {
                                            shashlik_map.load_kml_path(path)
                                        }
                                    }
                                },
                                SlintMapEvent::FeatureEnabled(feature, enabled) => match feature {
                                    Feature::SSAO => {
                                        shashlik_map.renderer.update_config(|config| {
                                            config.ssao_enabled = enabled;
                                        });
                                    },
                                    Feature::Shadows => {
                                        shashlik_map.renderer.update_config(|config| {
                                            config.shadow_enabled = enabled;
                                        });
                                    },
                                    Feature::MeshShader => {
                                        shashlik_map.renderer.update_config(|config| {
                                            config.x_real_mesh_shader_enabled = enabled;
                                        });
                                    }
                                },
                                SlintMapEvent::PreviewType(preview_type) => {
                                    shashlik_map.renderer.update_config(|config| {
                                        config.preview_type = preview_type;
                                    });
                                },
                                SlintMapEvent::TilesType(item) => {
                                    shashlik_map.update_tile_store(|tile_provider| {
                                        tile_provider.set_tiles_type(item);
                                    });

                                }
                            };
                        }

                        if curr_pan_state.pressed {
                            if let Some(prev_pan) = &prev_pan_state {
                                let delta_x = -(curr_pan_state.x - prev_pan.x);
                                let delta_y = -(curr_pan_state.y - prev_pan.y);
                                shashlik_map.pan_delta(delta_x, delta_y);
                            }
                            prev_pan_state = Some(curr_pan_state.clone());
                        } else {
                            prev_pan_state = None;
                        }

                        let curr_pinch_scale = app.get_current_scale();

                        if let Some(prev_scale) = &prev_pinch_scale {
                            let delta = curr_pinch_scale.value / prev_scale.value;
                            if curr_pinch_scale.value > 0.0 && delta != 0.0 {
                                shashlik_map.zoom_delta(delta, (curr_pinch_scale.x, curr_pinch_scale.y));
                            }
                        }

                        if curr_pinch_scale.value > 0.0 {
                            prev_pinch_scale = Some(curr_pinch_scale.clone());
                        } else {
                            prev_pinch_scale = None;
                        }

                        let target_texture = shashlik_map.update_and_render(());
                        app.set_texture(slint::Image::try_from(target_texture.unwrap()).unwrap());
                        app.window().request_redraw();
                    }
                }
                RenderingState::AfterRendering => {}
                RenderingState::RenderingTeardown => {}
                _ => panic!("Unhandled RenderingState "),
            }
        })
        .expect("Can't set Slint rendering_notifier");
}