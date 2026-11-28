// Jackson Coxson
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // hide console window on Windows in release

mod turbo;
use egui::{Color32, ComboBox, TextEdit};
use log::error;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use turbo::{Job, Options};

use idevice::{
    IdeviceError, IdeviceService,
    afc::{AfcClient, FileInfo, opcode::AfcFopenMode},
    crashreportcopymobile::CrashReportCopyMobileClient,
    house_arrest::HouseArrestClient,
    installation_proxy::InstallationProxyClient,
    lockdown::LockdownClient,
    provider::UsbmuxdProvider,
    usbmuxd::{UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice},
};
use rfd::FileDialog;

// Release builds have no console. Keep the most recent Rust panic locally so
// that an unexpected window exit can be distinguished from a transport error.
fn install_panic_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        if let Ok(mut file) =
            std::fs::File::create(std::env::temp_dir().join("AFC-Finder-Turbo-last-panic.txt"))
        {
            let _ = writeln!(
                file,
                "AFC Finder Turbo {} · {:?} · {}",
                env!("CARGO_PKG_VERSION"),
                std::time::SystemTime::now(),
                info
            );
        }
        previous(info);
    }));
}

fn install_fonts(ctx: &egui::Context) {
    const NAME: &str = "Noto Sans CJK SC";
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        NAME.into(),
        egui::FontData::from_static(include_bytes!("../assets/fonts/NotoSansCJKsc-Regular.otf"))
            .into(),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push(NAME.into());
    }
    ctx.set_fonts(fonts);
}

fn main() {
    install_panic_log();
    egui_logger::builder()
        .max_level(log::LevelFilter::Info)
        .init()
        .unwrap();
    let (gui_sender, gui_recv) = unbounded_channel();
    let (idevice_sender, mut idevice_receiver) = unbounded_channel();
    let (afc_sender, mut afc_receiver) = unbounded_channel();
    let (app_sender, mut app_receiver) = unbounded_channel::<AppCommands>();

    // Start with an initial device scan
    idevice_sender.send(IdeviceCommands::GetDevices).unwrap();

    let app = MyApp {
        devices: None,
        devices_placeholder: "Loading...".to_string(),
        selected_device: "".to_string(),
        gui_recv,
        idevice_sender: idevice_sender.clone(),
        afc_sender,
        app_sender,
        show_logs: false,
        afc_state: AfcState::default(),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    // Task for device discovery and basic info
    let gui_sender_dis = gui_sender.clone();
    rt.spawn(async move {
        while let Some(command) = idevice_receiver.recv().await {
            match command {
                IdeviceCommands::GetDevices => {
                    let mut uc = match UsbmuxdConnection::default().await {
                        Ok(u) => u,
                        Err(e) => {
                            gui_sender_dis.send(GuiCommands::NoUsbmuxd(e)).unwrap();
                            continue;
                        }
                    };

                    match uc.get_devices().await {
                        Ok(devs) => {
                            let mut selections = HashMap::new();
                            for dev in devs {
                                let p = dev.to_provider(UsbmuxdAddr::default(), "afc_gui");
                                let mut lc = match LockdownClient::connect(&p).await {
                                    Ok(l) => l,
                                    Err(e) => {
                                        error!("Failed to connect to lockdown: {e:?}");
                                        continue;
                                    }
                                };
                                let Ok(values) = lc.get_value(None, None).await else {
                                    error!("Device information unavailable; unlock the device and refresh.");continue;
                                };
                                let device_name = values
                                    .as_dictionary()
                                    .and_then(|x| x.get("DeviceName"))
                                    .and_then(|x| x.as_string())
                                    .unwrap_or("Apple device")
                                    .to_string();
                                selections.insert(device_name, dev);
                            }

                            gui_sender_dis
                                .send(GuiCommands::Devices(selections))
                                .unwrap();
                        }
                        Err(e) => {
                            gui_sender_dis
                                .send(GuiCommands::GetDevicesFailure(e))
                                .unwrap();
                        }
                    }
                }
            }
        }
    });

    // Task for AFC operations
    let gui_sender_afc = gui_sender.clone();
    rt.spawn(async move {
        let mut afc_client: Option<AfcClient> = None;
        // How we connected, so folder transfers can open extra connections
        let mut connection: Option<(Arc<UsbmuxdProvider>, AfcMode)> = None;

        while let Some(command) = afc_receiver.recv().await {
            match command {
                AfcCommands::Connect(dev, afc_mode) => {
                    afc_client = None;
                    connection = None;
                    let provider = Arc::new(dev.to_provider(UsbmuxdAddr::default(), "afc_gui"));
                    match connect_afc(&provider, &afc_mode).await {
                        Ok(client) => {
                            afc_client = Some(client);
                            connection = Some((provider, afc_mode));
                            gui_sender_afc
                                .send(GuiCommands::Afc(GuiAfcCommands::ConnectionStatus(Ok(()))))
                                .unwrap();
                        }
                        Err(e) => {
                            gui_sender_afc
                                .send(GuiCommands::Afc(GuiAfcCommands::ConnectionStatus(Err(
                                    e.to_string()
                                ))))
                                .unwrap();
                        }
                    }
                }
                AfcCommands::ListDirectory(path) => {
                    if let Some(client) = &mut afc_client {
                        // Get the initial list of names
                        let items_result = match client.list_dir(&path).await {
                            Ok(items) => {
                                let mut detailed_items = Vec::new();
                                // Iterate and get info for each item
                                for item in items {
                                    if !turbo::safe_name(&item) {
                                        continue;
                                    }
                                    // We need the full path to get info
                                    let full_path = format!("{path}/{item}");

                                    match client.get_file_info(&full_path).await {
                                        Ok(info) => {
                                            // Add the name and its info to our list
                                            detailed_items.push(AfcItem { name: item, info });
                                        }
                                        Err(e) => {
                                            // Log error and skip file if info fails
                                            error!("Failed to get info for {}: {:?}", full_path, e);
                                        }
                                    }
                                }
                                Ok(detailed_items)
                            }
                            Err(e) => Err(e.to_string()),
                        };

                        // Send the detailed list back to the GUI
                        gui_sender_afc
                            .send(GuiCommands::Afc(GuiAfcCommands::DirectoryListing(
                                items_result,
                            )))
                            .unwrap();
                    }
                }
                AfcCommands::Transfer(jobs, options) => {
                    if let Some((provider, mode)) = &connection {
                        // Keep the AFC command receiver alive if a dependency panics inside
                        // a transfer. Each transfer opens its own AFC sessions.
                        let provider = provider.clone();
                        let mode = mode.clone();
                        let progress = gui_sender_afc.clone();
                        let result = tokio::spawn(async move {
                            turbo::run(&provider, &mode, jobs, options, &progress).await
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(format!(
                                "Transfer interrupted ({e}); reconnect and retry to resume."
                            )
                            .into())
                        });
                        let _ = gui_sender_afc.send(GuiCommands::Afc(
                            GuiAfcCommands::OperationStatus(result.map_err(|e| e.to_string())),
                        ));
                    }
                }
                AfcCommands::CreateDirectory(path) => {
                    if let Some(client) = &mut afc_client {
                        let msg = match client.mk_dir(&path).await {
                            Ok(_) => Ok(format!("Created directory: {}", path)),
                            Err(e) => Err(e.to_string()),
                        };
                        gui_sender_afc
                            .send(GuiCommands::Afc(GuiAfcCommands::OperationStatus(msg)))
                            .unwrap();
                    }
                }
                AfcCommands::DeletePath(path) => {
                    if let Some(client) = &mut afc_client {
                        let msg = match client.remove_all(&path).await {
                            Ok(_) => Ok(format!("Deleted: {}", path)),
                            Err(e) => Err(e.to_string()),
                        };
                        gui_sender_afc
                            .send(GuiCommands::Afc(GuiAfcCommands::OperationStatus(msg)))
                            .unwrap();
                    }
                }
                AfcCommands::Disconnect => {
                    afc_client = None;
                    connection = None;
                }
            }
        }
    });

    let gui_sender_apps = gui_sender.clone();
    rt.spawn(async move {
        while let Some(command) = app_receiver.recv().await {
            match command {
                AppCommands::GetInstalledApps(dev) => {
                    let p = dev.to_provider(UsbmuxdAddr::default(), "afc_gui_apps");
                    let result = async {
                        let mut ic = InstallationProxyClient::connect(&p).await?;
                        let apps_plist = ic.get_apps(Some("User"), None).await?;
                        let mut apps_map = HashMap::new();
                        for (bundle_id, app_info) in apps_plist {
                            if let Some(name) = app_info
                                .as_dictionary()
                                .and_then(|dict| dict.get("CFBundleDisplayName"))
                                .and_then(|val| val.as_string())
                            {
                                apps_map.insert(name.to_string(), bundle_id);
                            } else {
                                // Fallback to bundle ID if display name is missing
                                if let Some(name) = app_info
                                    .as_dictionary()
                                    .and_then(|dict| dict.get("CFBundleIdentifier")) // CFBundleIdentifier often matches bundle_id
                                    .and_then(|val| val.as_string())
                                {
                                    apps_map.insert(name.to_string(), bundle_id);
                                } else {
                                    // Use bundle ID itself as name if nothing else works
                                    apps_map.insert(bundle_id.clone(), bundle_id);
                                }
                            }
                        }
                        Ok::<_, IdeviceError>(apps_map)
                    }
                    .await;

                    // Map IdeviceError to String for the GUI
                    let final_result = result.map_err(|e| e.to_string());

                    gui_sender_apps
                        .send(GuiCommands::InstalledApps(final_result))
                        .unwrap();
                }
            }
        }
    });

    let mut options = eframe::NativeOptions::default();
    // Smoother drag/resize on Windows/Linux
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        options.vsync = false;
        options.run_and_return = false;
        options.wgpu_options.present_mode = wgpu::PresentMode::AutoNoVsync;
    }

    // Prefer GL only on macOS Intel
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        options.renderer = eframe::Renderer::Glow;
    }

    #[cfg(target_os = "macos")]
    {
        options.viewport.icon = Some(std::sync::Arc::new(egui::IconData::default()));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let icon_bytes: &[u8] = include_bytes!("../icon.png");
        let d = eframe::icon_data::from_png_bytes(icon_bytes).expect("The icon data must be valid");
        options.viewport.icon = Some(std::sync::Arc::new(d));
    }

    eframe::run_native(
        &format!("AFC Finder Turbo v{}", env!("CARGO_PKG_VERSION")),
        options,
        Box::new(|c| {
            install_fonts(&c.egui_ctx);
            let ctx = c.egui_ctx.clone();
            rt.spawn(async move {
                loop {
                    ctx.request_repaint();
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
            });
            Ok(Box::new(app))
        }),
    )
    .unwrap();
}

type TransferError = Box<dyn std::error::Error + Send + Sync>;

async fn connect_afc(
    provider: &UsbmuxdProvider,
    afc_mode: &AfcMode,
) -> Result<AfcClient, IdeviceError> {
    match afc_mode {
        AfcMode::Root => AfcClient::connect(provider).await,
        AfcMode::Documents(bundle_id) => {
            HouseArrestClient::connect(provider)
                .await?
                .vend_documents(bundle_id)
                .await
        }
        AfcMode::Container(bundle_id) => {
            HouseArrestClient::connect(provider)
                .await?
                .vend_container(bundle_id)
                .await
        }
        AfcMode::CrashReports => Ok(CrashReportCopyMobileClient::connect(provider)
            .await?
            .to_afc_client()),
    }
}

// Commands sent from the GUI to the backend tasks
enum IdeviceCommands {
    GetDevices,
}

#[derive(Clone, Debug, PartialEq, Default)]
enum AfcMode {
    #[default]
    Root,
    Documents(String),
    Container(String),
    CrashReports,
}

enum AfcCommands {
    Connect(UsbmuxdDevice, AfcMode),
    Disconnect,
    ListDirectory(String),
    Transfer(Vec<Job>, Options),
    CreateDirectory(String),
    DeletePath(String),
}

enum AppCommands {
    GetInstalledApps(UsbmuxdDevice),
}

// Commands sent from backend tasks to the GUI
enum GuiCommands {
    NoUsbmuxd(IdeviceError),
    GetDevicesFailure(IdeviceError),
    Devices(HashMap<String, UsbmuxdDevice>),
    Afc(GuiAfcCommands),
    InstalledApps(Result<HashMap<String, String>, String>),
}

enum GuiAfcCommands {
    ConnectionStatus(Result<(), String>),
    DirectoryListing(Result<Vec<AfcItem>, String>),
    OperationStatus(Result<String, String>),
    Progress(String, f32),
    Checks(turbo::Checks),
}

// Main application state
struct MyApp {
    devices: Option<HashMap<String, UsbmuxdDevice>>,
    devices_placeholder: String,
    selected_device: String,
    afc_state: AfcState,
    gui_recv: UnboundedReceiver<GuiCommands>,
    idevice_sender: UnboundedSender<IdeviceCommands>,
    afc_sender: UnboundedSender<AfcCommands>,
    app_sender: UnboundedSender<AppCommands>,
    show_logs: bool,
}

#[derive(Default)]
struct AfcState {
    is_connected: bool,
    current_path: String,
    directory_listing: Option<Result<Vec<AfcItem>, String>>,
    status_message: String,
    selected_item: Option<String>,
    new_folder_name: String,
    show_new_folder_popup: bool,
    afc_mode: AfcMode,
    bundle_id_input: String,
    installed_apps: Option<Result<HashMap<String, String>, String>>,
    apps_loading: bool,
    transfer_progress: Option<f32>,
    checks: Option<turbo::Checks>,
    options: Options,
    marked: BTreeSet<String>,
    sort_column: SortColumn,
    sort_direction: SortDirection,
}

#[derive(Clone, Debug)]
pub struct AfcItem {
    pub name: String,
    pub info: FileInfo,
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f32 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f32 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", bytes as f32 / (1024.0 * 1024.0 * 1024.0))
    }
}

// Add state for sorting
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum SortColumn {
    #[default]
    Name,
    Size,
    Modified,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum SortDirection {
    #[default]
    Ascending,
    Descending,
}

// Implement Default for SortColumn and SortDirection if needed, or initialize in AfcState::default()

impl eframe::App for MyApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Process messages from backend tasks
        while let Ok(msg) = self.gui_recv.try_recv() {
            ctx.request_repaint();
            match msg {
                GuiCommands::NoUsbmuxd(err) => {
                    self.devices_placeholder = format!("Failed to connect to usbmuxd: {:?}", err);
                }
                GuiCommands::GetDevicesFailure(err) => {
                    self.devices_placeholder = format!("Failed to get device list: {:?}", err);
                }
                GuiCommands::Devices(devs) => {
                    if self.selected_device.is_empty()
                        && devs.len() == 1
                        && let Some(name) = devs.keys().next()
                    {
                        self.selected_device = name.clone();
                        // Reset AFC state when auto-selecting
                        self.afc_state = AfcState::default();
                        self.afc_sender.send(AfcCommands::Disconnect).unwrap();
                    }

                    self.devices = Some(devs);
                }
                GuiCommands::InstalledApps(result) => {
                    self.afc_state.installed_apps = Some(result);
                    self.afc_state.apps_loading = false; // Mark as loaded (or failed)
                }
                GuiCommands::Afc(afc_msg) => match afc_msg {
                    GuiAfcCommands::ConnectionStatus(Ok(_)) => {
                        self.afc_state.is_connected = true;
                        self.afc_state.current_path = match self.afc_state.afc_mode {
                            AfcMode::Documents(_) => "/Documents".to_string(),
                            _ => "/".to_string(),
                        };
                        self.afc_sender
                            .send(AfcCommands::ListDirectory(
                                self.afc_state.current_path.clone(),
                            ))
                            .unwrap();
                    }
                    GuiAfcCommands::ConnectionStatus(Err(e)) => {
                        self.afc_state.status_message = format!("Connection failed: {}", e);
                    }
                    GuiAfcCommands::DirectoryListing(listing) => {
                        self.afc_state.directory_listing = Some(listing);
                        self.afc_state.selected_item = None; // Deselect on navigation
                        self.afc_state.marked.clear();
                    }
                    GuiAfcCommands::Checks(checks) => self.afc_state.checks = Some(checks),
                    GuiAfcCommands::Progress(label, fraction) => {
                        self.afc_state.status_message = label;
                        self.afc_state.transfer_progress = Some(fraction);
                    }
                    GuiAfcCommands::OperationStatus(result) => {
                        match result {
                            Ok(msg) => self.afc_state.status_message = msg,
                            Err(e) => self.afc_state.status_message = format!("Error: {}", e),
                        }
                        // Clear both upload and download progress
                        self.afc_state.transfer_progress = None;
                        self.afc_state.checks = None;

                        // Refresh directory listing (existing logic)
                        self.afc_sender
                            .send(AfcCommands::ListDirectory(
                                self.afc_state.current_path.clone(),
                            ))
                            .unwrap();
                    }
                },
            }
        }

        egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("AFC Finder Turbo");
                ui.separator();
                if let Some(devs) = &self.devices {
                    ComboBox::from_label("Device")
                        .selected_text(&self.selected_device)
                        .show_ui(ui, |ui| {
                            for name in devs.keys() {
                                if ui
                                    .selectable_value(&mut self.selected_device, name.clone(), name)
                                    .clicked()
                                {
                                    // Disconnect if we switch devices
                                    self.afc_state = AfcState::default();
                                    self.afc_sender.send(AfcCommands::Disconnect).unwrap();
                                }
                            }
                        });
                } else {
                    ui.label(&self.devices_placeholder);
                }

                if ui.button("Refresh Devices").clicked() {
                    self.selected_device = "".to_string();
                    self.afc_state = AfcState::default();
                    self.idevice_sender
                        .send(IdeviceCommands::GetDevices)
                        .unwrap();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.toggle_value(&mut self.show_logs, "⛭ Logs");
                });
            });
        });

        if self.show_logs {
            egui::Window::new("Logs")
                .open(&mut self.show_logs)
                .show(ctx, |ui| {
                    ui.collapsing("字体许可 · Noto Sans CJK SC", |ui| {
                        ui.label(include_str!("../assets/fonts/OFL.txt"));
                    });
                    egui_logger::logger_ui().show(ui);
                });
        }

        egui::TopBottomPanel::bottom("bottom_panel").show(ctx, |ui| {
            ui.label(&self.afc_state.status_message);
            if let Some(fraction) = self.afc_state.transfer_progress {
                ui.add(
                    egui::ProgressBar::new(fraction).text(format!("传输 {:.1}%", fraction * 100.0)),
                );
            }
            if let Some((pass, others)) = self.afc_state.checks.as_ref().and_then(|c| c.current()) {
                let done = pass.bytes();
                let fraction = if pass.total == 0 {
                    1.0
                } else {
                    (done as f64 / pass.total as f64).clamp(0.0, 1.0) as f32
                };
                let more = if others > 0 {
                    format!("（另有 {others} 项）")
                } else {
                    String::new()
                };
                ui.label(format!("SHA-256 · {} · {}{more}", pass.phase, pass.name));
                ui.add(egui::ProgressBar::new(fraction).text(format!(
                    "{:.1}%   {} / {}",
                    fraction * 100.0,
                    format_size(done as usize),
                    format_size(pass.total as usize)
                )));
            }
        });

        if !self.selected_device.is_empty() && !self.afc_state.is_connected {
            self.render_connection_ui(ctx);
        } else if self.afc_state.is_connected {
            self.render_explorer_ui(ctx);
        } else {
            self.render_default_ui(ctx);
        }
    }
}

impl MyApp {
    fn render_default_ui(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("Select a device to continue");
        });
    }

    fn render_connection_ui(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Connect to AFC");
            ui.separator();

            let requires_bundle_id = !matches!(self.afc_state.afc_mode, AfcMode::Root,)
                && !matches!(self.afc_state.afc_mode, AfcMode::CrashReports);

            // Trigger app fetch if needed and not already loading/loaded
            if requires_bundle_id
                && self.afc_state.installed_apps.is_none()
                && !self.afc_state.apps_loading
                && let Some(dev) = self
                    .devices
                    .as_ref()
                    .and_then(|d| d.get(&self.selected_device))
            {
                self.app_sender
                    .send(AppCommands::GetInstalledApps(dev.clone()))
                    .unwrap();
                self.afc_state.apps_loading = true; // Set loading flag
                self.afc_state.status_message = "Loading installed apps...".to_string();
            }

            ui.radio_value(&mut self.afc_state.afc_mode, AfcMode::Root, "AFC Jail");
            ui.radio_value(
                &mut self.afc_state.afc_mode,
                AfcMode::Documents("".into()), // Use dummy value, actual ID is in bundle_id_input
                "Application Documents",
            );
            ui.radio_value(
                &mut self.afc_state.afc_mode,
                AfcMode::Container("".into()), // Use dummy value
                "Application Container",
            );
            ui.radio_value(
                &mut self.afc_state.afc_mode,
                AfcMode::CrashReports,
                "Crash Repots",
            );

            if requires_bundle_id {
                ui.separator();
                ui.label("Application:");

                // --- Searchable Bundle ID Input ---
                ui.add(
                    TextEdit::singleline(&mut self.afc_state.bundle_id_input)
                        .hint_text("Type App Name or Bundle ID..."),
                );

                match &self.afc_state.installed_apps {
                    Some(Ok(apps)) => {
                        let filter = self.afc_state.bundle_id_input.to_lowercase();
                        let filtered_apps: Vec<_> = apps
                            .iter()
                            .filter(|(name, id)| {
                                filter.is_empty() || // Show all if filter is empty
                                name.to_lowercase().contains(&filter) ||
                                id.to_lowercase().contains(&filter)
                            })
                            .collect();

                        ui.label(format!("{} apps found:", filtered_apps.len())); // Show count

                        egui::ScrollArea::vertical()
                            .max_height(200.0)
                            .show(ui, |ui| {
                                if filtered_apps.is_empty() && !filter.is_empty() {
                                    ui.label("(No matching apps found)");
                                } else {
                                    for (name, id) in filtered_apps {
                                        let label = format!("{} ({})", name, id);
                                        // Use selectable_value to visually indicate selection and set the input field
                                        if ui
                                            .selectable_value(
                                                &mut self.afc_state.bundle_id_input,
                                                id.clone(),
                                                label,
                                            )
                                            .clicked()
                                        {}
                                    }
                                }
                            });
                    }
                    Some(Err(e)) => {
                        ui.colored_label(Color32::RED, format!("Error loading apps: {}", e));
                    }
                    None => {
                        if self.afc_state.apps_loading {
                            ui.spinner();
                            ui.label("Loading apps...");
                        } else {
                            // This case might happen briefly before the request is sent
                            ui.label("...");
                        }
                    }
                }
                // --- End Searchable Input ---
                ui.separator();
            }

            // Make sure bundle ID is not empty if required before allowing connection
            let can_connect = !requires_bundle_id || !self.afc_state.bundle_id_input.is_empty();

            if ui
                .add_enabled(can_connect, egui::Button::new("Connect"))
                .clicked()
                && let Some(dev) = self
                    .devices
                    .as_ref()
                    .and_then(|d| d.get(&self.selected_device))
            {
                // Use the final value from bundle_id_input
                let mode = match self.afc_state.afc_mode.clone() {
                    AfcMode::Root => AfcMode::Root,
                    AfcMode::Documents(_) => {
                        AfcMode::Documents(self.afc_state.bundle_id_input.clone())
                    }
                    AfcMode::Container(_) => {
                        AfcMode::Container(self.afc_state.bundle_id_input.clone())
                    }
                    AfcMode::CrashReports => AfcMode::CrashReports,
                };
                self.afc_sender
                    .send(AfcCommands::Connect(dev.clone(), mode))
                    .unwrap();
                self.afc_state.status_message = "Connecting...".to_string();
            }
        });
    }

    fn render_explorer_ui(&mut self, ctx: &egui::Context) {
        // --- Popups ---
        if self.afc_state.show_new_folder_popup {
            egui::Window::new("Create New Folder")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.text_edit_singleline(&mut self.afc_state.new_folder_name);
                    ui.horizontal(|ui| {
                        if ui.button("Create").clicked() {
                            let new_path = format!(
                                "{}/{}",
                                &self.afc_state.current_path, self.afc_state.new_folder_name
                            );
                            self.afc_sender
                                .send(AfcCommands::CreateDirectory(new_path))
                                .unwrap();
                            self.afc_state.show_new_folder_popup = false;
                            self.afc_state.new_folder_name.clear();
                        }
                        if ui.button("Cancel").clicked() {
                            self.afc_state.show_new_folder_popup = false;
                            self.afc_state.new_folder_name.clear();
                        }
                    });
                });
        }

        // --- Main UI ---
        egui::CentralPanel::default().show(ctx, |ui| {
            // Toolbar
            ui.horizontal(|ui| {
                // Determine jail root and if we are at it
                let jail_root = match self.afc_state.afc_mode {
                    AfcMode::Documents(_) => "/Documents",
                    _ => "/",
                };
                let at_jail_root = self.afc_state.current_path == jail_root;

                // Disable "Up" button if at jail root
                if ui
                    .add_enabled(!at_jail_root, egui::Button::new("⬆ Up"))
                    .clicked()
                    && let Some(parent) = Path::new(&self.afc_state.current_path).parent()
                {
                    self.afc_state.status_message = "Loading directory...".to_string();
                    let parent_str = parent.to_string_lossy().to_string();

                    // Ensure we don't navigate "up" past the jail root
                    self.afc_state.current_path = if parent_str.len() < jail_root.len() {
                        jail_root.to_string()
                    } else {
                        parent_str
                    };

                    self.afc_sender
                        .send(AfcCommands::ListDirectory(
                            self.afc_state.current_path.clone(),
                        ))
                        .unwrap();
                }

                // --- Editable path bar ---
                let mut trigger_nav = false;

                // Manually lay out the TextEdit and "Go" button to fill space
                let go_button_width = 35.0; // Width for "Go" button
                let text_edit_width =
                    ui.available_width() - go_button_width - ui.spacing().item_spacing.x;

                let response = ui.add_sized(
                    [text_edit_width, ui.available_height()],
                    egui::TextEdit::singleline(&mut self.afc_state.current_path)
                        .font(egui::TextStyle::Monospace),
                );

                // Trigger navigation on "Enter"
                if response.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                    trigger_nav = true;
                }

                // Trigger navigation on "Go" button click
                if ui.button("Go").clicked() {
                    trigger_nav = true;
                }

                if trigger_nav {
                    self.afc_state.status_message = "Loading directory...".to_string();
                    self.afc_sender
                        .send(AfcCommands::ListDirectory(
                            self.afc_state.current_path.clone(),
                        ))
                        .unwrap();
                }
            });
            ui.separator();

            ui.horizontal_wrapped(|ui| {
                ui.label("Upload to");
                ui.radio_value(&mut self.afc_state.options.private_upload, false, "Current folder")
                    .on_hover_text("Keep the original name here. Avoid other apps writing the same name during upload.");
                ui.radio_value(&mut self.afc_state.options.private_upload, true, "New private folder");
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("AFC connections");
                for n in [1, 2, 4, 8, 16] { ui.selectable_value(&mut self.afc_state.options.lanes, n, n.to_string()); }
                ui.label("Block");
                for (n, label) in [(65536, "64 KiB"), (262144, "256 KiB"), (1048576, "1 MiB"), (4194304, "4 MiB")] {
                    ui.selectable_value(&mut self.afc_state.options.block, n, label);
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui.button("Upload Files...").clicked() && let Some(paths) = FileDialog::new().pick_files() {
                    let jobs = paths.into_iter().map(|p| Job::Upload(p, self.afc_state.current_path.clone())).collect();
                    let _ = self.afc_sender.send(AfcCommands::Transfer(jobs, self.afc_state.options));
                }
                if !self.afc_state.marked.is_empty() && ui.button(format!("Download checked ({})", self.afc_state.marked.len())).clicked()
                    && let Some(dir) = FileDialog::new().pick_folder() {
                    let jobs = self.afc_state.marked.iter().map(|name| Job::Download(format!("{}/{}", self.afc_state.current_path,name), dir.join(name))).collect();
                    let _ = self.afc_sender.send(AfcCommands::Transfer(jobs,self.afc_state.options));
                }
                if !self.afc_state.marked.is_empty() && ui.button("Exchange files...").on_hover_text("Upload local files and download checked device items in one pool").clicked()
                    && let Some(paths)=FileDialog::new().set_title("Choose files to upload").pick_files()
                    && let Some(dir)=FileDialog::new().set_title("Download checked items into").pick_folder() {
                    let base=&self.afc_state.current_path;
                    let mut jobs:Vec<_>=paths.into_iter().map(|p|Job::Upload(p,base.clone())).collect();
                    jobs.extend(self.afc_state.marked.iter().map(|name|Job::Download(format!("{base}/{name}"),dir.join(name))));
                    let _=self.afc_sender.send(AfcCommands::Transfer(jobs,self.afc_state.options));
                }

                if ui.button("Upload Folder...").clicked()
                    && let Some(local_folder_path) = FileDialog::new()
                        .set_title("Select Folder to Upload")
                        .pick_folder()
                {
                    let _ = self.afc_sender.send(AfcCommands::Transfer(vec![Job::Upload(local_folder_path, self.afc_state.current_path.clone())], self.afc_state.options));
                }

                if ui.button("New Folder...").clicked() {
                    self.afc_state.show_new_folder_popup = true;
                }
                ui.add_enabled(
                    self.afc_state.selected_item.is_some(),
                    egui::Button::new("Download"),
                )
                .on_hover_text("Select a file to download")
                .clicked()
                .then(|| {
                    if let Some(selected_name) = &self.afc_state.selected_item {
                        // Find the corresponding AfcItem to check its type
                        let selected_item_info = self
                            .afc_state
                            .directory_listing
                            .as_ref()
                            .and_then(|res| res.as_ref().ok()) // &Result<...> -> Option<&Vec<...>>
                            .and_then(|items| items.iter().find(|i| &i.name == selected_name)); // Option<&AfcItem>

                        if let Some(item) = selected_item_info {
                            let is_dir = item.info.st_ifmt == "S_IFDIR";
                            let remote_path =
                                format!("{}/{}", self.afc_state.current_path, selected_name);

                            if is_dir {
                                // Prompt for local save *directory*
                                if let Some(local_save_dir) = FileDialog::new()
                                    .set_directory("/") // Start at root or user's home?
                                    .set_title("Select Download Location for Folder")
                                    // Use file_name of the remote dir as suggestion
                                    .set_file_name(&item.name)
                                    .pick_folder()
                                // Use pick_folder
                                {
                                    // The user selected a directory. We might want to create the
                                    // target folder *inside* this selected directory.
                                    let final_local_path = local_save_dir.join(&item.name);

                                    self.afc_state.status_message =
                                        format!("Starting download of folder {}...", item.name);
                                    self.afc_sender
                                        .send(AfcCommands::Transfer(vec![Job::Download(remote_path, final_local_path)], self.afc_state.options))
                                        .unwrap();
                                }
                            } else {
                                // Prompt for local save *file* (existing logic)
                                if let Some(local_save_path) = FileDialog::new()
                                    .set_file_name(selected_name) // Use file_name directly
                                    .save_file()
                                {
                                    self.afc_state.status_message =
                                        format!("Starting download of file {}...", item.name);
                                    self.afc_sender
                                        .send(AfcCommands::Transfer(vec![Job::Download(remote_path, local_save_path)], self.afc_state.options))
                                        .unwrap();
                                }
                            }
                        } else {
                            // This case should ideally not happen if an item is selected
                            self.afc_state.status_message =
                                "Error: Could not find selected item info.".to_string();
                            error!(
                                "Selected item '{}' not found in directory listing state.",
                                selected_name
                            );
                        }
                    }
                });

                ui.add_enabled(
                    self.afc_state.selected_item.is_some(),
                    egui::Button::new("Delete"),
                )
                .on_hover_text("Select an item to delete")
                .clicked()
                .then(|| {
                    if let Some(selected) = &self.afc_state.selected_item {
                        let path_to_delete = format!("{}/{selected}", self.afc_state.current_path);
                        self.afc_sender
                            .send(AfcCommands::DeletePath(path_to_delete))
                            .unwrap();
                    }
                });
            });
            ui.separator();

            egui::Grid::new("directory_header")
                .num_columns(4)
                .striped(false) // No stripes for header
                .show(ui, |ui| {
                    ui.label("Pick");
                    // Clickable Header: Name
                    if ui.button("Name").clicked() {
                        if self.afc_state.sort_column == SortColumn::Name {
                            self.afc_state.sort_direction = match self.afc_state.sort_direction {
                                SortDirection::Ascending => SortDirection::Descending,
                                SortDirection::Descending => SortDirection::Ascending,
                            };
                        } else {
                            self.afc_state.sort_column = SortColumn::Name;
                            self.afc_state.sort_direction = SortDirection::Ascending;
                        }
                    }
                    // Clickable Header: Size
                    if ui.button("Size").clicked() {
                        if self.afc_state.sort_column == SortColumn::Size {
                            self.afc_state.sort_direction = match self.afc_state.sort_direction {
                                SortDirection::Ascending => SortDirection::Descending,
                                SortDirection::Descending => SortDirection::Ascending,
                            };
                        } else {
                            self.afc_state.sort_column = SortColumn::Size;
                            self.afc_state.sort_direction = SortDirection::Ascending;
                        }
                    }
                    // Clickable Header: Date Modified
                    if ui.button("Date Modified").clicked() {
                        if self.afc_state.sort_column == SortColumn::Modified {
                            self.afc_state.sort_direction = match self.afc_state.sort_direction {
                                SortDirection::Ascending => SortDirection::Descending,
                                SortDirection::Descending => SortDirection::Ascending,
                            };
                        } else {
                            self.afc_state.sort_column = SortColumn::Modified;
                            self.afc_state.sort_direction = SortDirection::Ascending;
                        }
                    }
                    ui.end_row();
                });

            // Directory Listing
            egui::ScrollArea::vertical().show(ui, |ui| {
                match &mut self.afc_state.directory_listing {
                    // Need mutable access to sort
                    Some(Ok(items)) => {
                        // --- Apply Sorting ---
                        let sort_col = self.afc_state.sort_column;
                        let sort_dir = self.afc_state.sort_direction;
                        items.sort_by(|a, b| {
                            let ordering = match sort_col {
                                SortColumn::Name => {
                                    a.name.to_lowercase().cmp(&b.name.to_lowercase())
                                }
                                SortColumn::Size => a.info.size.cmp(&b.info.size),
                                SortColumn::Modified => a.info.modified.cmp(&b.info.modified),
                            };
                            match sort_dir {
                                SortDirection::Ascending => ordering,
                                SortDirection::Descending => ordering.reverse(),
                            }
                        });
                        // --- End Sorting ---

                        // Display using Grid
                        egui::Grid::new("directory_listing_grid")
                            .num_columns(4)
                            .striped(true) // Enable stripes for items
                            .show(ui, |ui| {
                                for afc_item in items {
                                    let item_name = &afc_item.name;
                                    let is_dir = afc_item.info.st_ifmt == "S_IFDIR";
                                    let icon = if is_dir { "📁" } else { "📄" };
                                    let label_text = format!("{} {}", icon, item_name);

                                    // Create a selectable label for the name column
                                    let mut checked = self.afc_state.marked.contains(item_name);
                                    if ui.checkbox(&mut checked, "").changed() {
                                        if checked { self.afc_state.marked.insert(item_name.clone()); } else { self.afc_state.marked.remove(item_name); }
                                    }
                                    let name_label = egui::Button::selectable(
                                        self.afc_state.selected_item.as_deref() == Some(item_name),
                                        label_text,
                                    );
                                    let response = ui.add(name_label);

                                    // Handle clicks on the name label
                                    if response.clicked() {
                                        self.afc_state.selected_item = Some(item_name.clone());
                                    }
                                    if response.double_clicked() && is_dir {
                                        self.afc_state.status_message =
                                            "Loading directory...".to_string();
                                        self.afc_state.current_path = format!(
                                            "{}/{item_name}",
                                            if self.afc_state.current_path == "/" {
                                                ""
                                            } else {
                                                self.afc_state.current_path.as_str()
                                            }
                                        );
                                        self.afc_sender
                                            .send(AfcCommands::ListDirectory(
                                                self.afc_state.current_path.clone(),
                                            ))
                                            .unwrap();
                                    }

                                    // Size Column (show "--" for directories)
                                    let size_str = if is_dir {
                                        "--".to_string()
                                    } else {
                                        format_size(afc_item.info.size)
                                    };
                                    ui.label(size_str);

                                    // Modified Date Column
                                    let modified_str =
                                        afc_item.info.modified.format("%Y-%m-%d %H:%M").to_string();
                                    ui.label(modified_str);

                                    ui.end_row();
                                }
                            });
                    }
                    Some(Err(e)) => {
                        ui.colored_label(Color32::RED, e);
                    }
                    None => {
                        ui.label("Loading directory...");
                    }
                }
            });
        });
    }
}

#[cfg(test)]
mod tests;
