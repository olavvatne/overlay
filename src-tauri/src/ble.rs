/// Platform-native BLE GATT layer listener.
///
/// macOS: Uses CoreBluetooth via objc2 — finds already-connected peripherals.
/// Windows: Uses WinRT Bluetooth APIs — finds paired/connected devices.
///
/// Emits "gatt-layer-changed" events to the Tauri frontend with { layer: u8 }.
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::sync::{watch, Mutex};
use tokio::time::Duration;

/// Payload emitted to the frontend.
#[derive(Clone, serde::Serialize)]
pub struct GattLayerEvent {
    pub layer: u8,
}

#[derive(Clone, serde::Serialize)]
pub struct GattStatusEvent {
    pub status: String,
}

/// Shared state for Tauri commands.
pub struct BleState {
    pub control_tx: watch::Sender<bool>,
    pub device_name: Arc<Mutex<Option<String>>>,
}

impl BleState {
    pub fn new() -> Self {
        let (control_tx, _) = watch::channel(false);
        Self {
            control_tx,
            device_name: Arc::new(Mutex::new(None)),
        }
    }

    pub fn spawn_worker(&self, app: AppHandle) {
        let mut control_rx = self.control_tx.subscribe();
        let device_name = self.device_name.clone();

        tauri::async_runtime::spawn(async move {
            loop {
                // Wait until enabled
                while !*control_rx.borrow_and_update() {
                    if control_rx.changed().await.is_err() {
                        return;
                    }
                }

                let name = {
                    let lock = device_name.lock().await;
                    match lock.clone() {
                        Some(n) => n,
                        None => {
                            eprintln!("[ble] No device name configured");
                            let _ = control_rx.changed().await;
                            continue;
                        }
                    }
                };

                eprintln!("[ble] Looking for \"{}\"", name);
                let _ = app.emit(
                    "gatt-status",
                    GattStatusEvent {
                        status: "connecting".into(),
                    },
                );
                if let Err(e) = platform::run_session(&app, &name, &mut control_rx).await {
                    eprintln!("[ble] Session error: {e}");
                    let _ = app.emit(
                        "gatt-status",
                        GattStatusEvent {
                            status: "error".into(),
                        },
                    );
                    // Wait before retrying
                    tokio::time::sleep(Duration::from_secs(3)).await;
                } else {
                    let _ = app.emit(
                        "gatt-status",
                        GattStatusEvent {
                            status: "disconnected".into(),
                        },
                    );
                }
                eprintln!("[ble] Session ended, will retry if still enabled");
            }
        });
    }
}

pub async fn wait_for_disable(rx: &mut watch::Receiver<bool>) {
    loop {
        if !*rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

// --- Tauri commands ---

#[tauri::command]
pub async fn gatt_start(
    state: tauri::State<'_, BleState>,
    device_name: String,
) -> Result<(), String> {
    {
        let mut name = state.device_name.lock().await;
        *name = Some(device_name);
    }
    let _ = state.control_tx.send(true);
    Ok(())
}

#[tauri::command]
pub async fn gatt_stop(state: tauri::State<'_, BleState>) -> Result<(), String> {
    let _ = state.control_tx.send(false);
    Ok(())
}

// --- Platform implementations ---

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
    use objc2_core_bluetooth::{
        CBCentralManager, CBCentralManagerDelegate, CBCharacteristic, CBManagerState, CBPeripheral,
        CBPeripheralDelegate, CBService, CBUUID,
    };
    use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};

    /// Safety: Apple documents CBCentralManager as thread-safe.
    /// The objc2 bindings are conservative; we use this wrapper for the async context.
    struct SendCb<T>(T);
    unsafe impl<T> Send for SendCb<T> {}
    unsafe impl<T> Sync for SendCb<T> {}

    const SERVICE_UUID_STR: &str = "1FBA28CE-85E4-4E3C-B761-7D8B3A2C56E9";
    const CHAR_UUID_STR: &str = "2FBA28CE-85E4-4E3C-B761-7D8B3A2C56E9";

    /// Events from CoreBluetooth delegate → async runtime.
    enum CbEvent {
        ValueUpdated(u8),
        Error(String),
        Connected,
    }

    pub async fn run_session(
        app: &AppHandle,
        device_name: &str,
        control_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CbEvent>();

        // Create delegate and manager in a scope to ensure !Send types
        // don't exist as named locals across await points.
        let (_manager, _delegate) = {
            let service_uuid = unsafe {
                let s = NSString::from_str(SERVICE_UUID_STR);
                CBUUID::UUIDWithString(&s)
            };
            let char_uuid = unsafe {
                let s = NSString::from_str(CHAR_UUID_STR);
                CBUUID::UUIDWithString(&s)
            };

            let delegate = BleDelegate::new(tx, device_name.to_string(), service_uuid, char_uuid);

            let manager: Retained<CBCentralManager> = unsafe {
                let mgr = CBCentralManager::init(CBCentralManager::alloc());
                let delegate_obj: &ProtocolObject<dyn CBCentralManagerDelegate> =
                    ProtocolObject::from_ref(&*delegate);
                mgr.setDelegate(Some(delegate_obj));
                mgr
            };

            // Store manager reference in delegate so callbacks can call connect
            *delegate.ivars().manager.lock().unwrap() = Some(manager.clone());

            // Check if already powered on
            let state = unsafe { manager.state() };
            if state == CBManagerState::PoweredOn {
                delegate.find_connected_peripheral(&manager);
            }

            // Return Send-wrapped versions to hold across await
            (SendCb(manager), SendCb(delegate))
        };

        // Process events
        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        Some(CbEvent::ValueUpdated(layer)) => {
                            eprintln!("[ble-macos] Layer: {layer}");
                            let _ = app.emit("gatt-layer-changed", GattLayerEvent { layer });
                        }
                        Some(CbEvent::Error(e)) => {
                            return Err(e);
                        }
                        Some(CbEvent::Connected) => {
                            eprintln!("[ble-macos] Connected and subscribed");
                        }
                        None => {
                            return Err("Channel closed".to_string());
                        }
                    }
                }
                _ = wait_for_disable(control_rx) => {
                    // Clean up: remove delegate so no more callbacks
                    unsafe { _manager.0.setDelegate(None); }
                    return Ok(());
                }
            }
        }
    }

    // --- Delegate class ---

    struct DelegateIvars {
        tx: tokio::sync::mpsc::UnboundedSender<CbEvent>,
        device_name: String,
        service_uuid: Retained<CBUUID>,
        char_uuid: Retained<CBUUID>,
        manager: std::sync::Mutex<Option<Retained<CBCentralManager>>>,
        peripheral: std::sync::Mutex<Option<Retained<CBPeripheral>>>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "ErgoBleDelegate"]
        #[ivars = DelegateIvars]
        struct BleDelegate;

        unsafe impl NSObjectProtocol for BleDelegate {}

        unsafe impl CBCentralManagerDelegate for BleDelegate {
            #[unsafe(method(centralManagerDidUpdateState:))]
            fn central_manager_did_update_state(&self, central: &CBCentralManager) {
                let state = unsafe { central.state() };
                if state == CBManagerState::PoweredOn {
                    eprintln!("[ble-macos] Bluetooth powered on");
                    self.find_connected_peripheral(central);
                } else {
                    let _ = self.ivars().tx.send(CbEvent::Error(format!(
                        "Bluetooth not available (state: {})",
                        state.0
                    )));
                }
            }

            #[unsafe(method(centralManager:didConnectPeripheral:))]
            fn did_connect(&self, _central: &CBCentralManager, peripheral: &CBPeripheral) {
                eprintln!("[ble-macos] Connected, discovering services");
                let svc_array = unsafe { NSArray::arrayWithObject(&*self.ivars().service_uuid) };
                unsafe {
                    peripheral.discoverServices(Some(&*svc_array));
                }
            }

            #[unsafe(method(centralManager:didFailToConnectPeripheral:error:))]
            fn did_fail_to_connect(
                &self,
                _central: &CBCentralManager,
                _peripheral: &CBPeripheral,
                error: Option<&NSError>,
            ) {
                let msg = error
                    .map(|e| format!("{}", e))
                    .unwrap_or_else(|| "unknown".to_string());
                let _ = self
                    .ivars()
                    .tx
                    .send(CbEvent::Error(format!("Connect failed: {msg}")));
            }

            #[unsafe(method(centralManager:didDisconnectPeripheral:error:))]
            fn did_disconnect(
                &self,
                _central: &CBCentralManager,
                _peripheral: &CBPeripheral,
                error: Option<&NSError>,
            ) {
                let msg = error
                    .map(|e| format!("{}", e))
                    .unwrap_or_else(|| "disconnected".to_string());
                let _ = self
                    .ivars()
                    .tx
                    .send(CbEvent::Error(format!("Disconnected: {msg}")));
            }
        }

        unsafe impl CBPeripheralDelegate for BleDelegate {
            #[unsafe(method(peripheral:didDiscoverServices:))]
            fn did_discover_services(&self, peripheral: &CBPeripheral, error: Option<&NSError>) {
                if let Some(e) = error {
                    let _ = self
                        .ivars()
                        .tx
                        .send(CbEvent::Error(format!("Service discovery: {e}")));
                    return;
                }
                let services = unsafe { peripheral.services() };
                if let Some(services) = services {
                    let char_array = unsafe { NSArray::arrayWithObject(&*self.ivars().char_uuid) };
                    for i in 0..services.count() {
                        let service = &services.objectAtIndex(i);
                        unsafe {
                            peripheral
                                .discoverCharacteristics_forService(Some(&*char_array), service);
                        }
                    }
                }
            }

            #[unsafe(method(peripheral:didDiscoverCharacteristicsForService:error:))]
            fn did_discover_characteristics(
                &self,
                peripheral: &CBPeripheral,
                service: &CBService,
                error: Option<&NSError>,
            ) {
                if let Some(e) = error {
                    let _ = self
                        .ivars()
                        .tx
                        .send(CbEvent::Error(format!("Char discovery: {e}")));
                    return;
                }
                let chars = unsafe { service.characteristics() };
                if let Some(chars) = chars {
                    for i in 0..chars.count() {
                        let c = &chars.objectAtIndex(i);
                        let c_uuid = unsafe { c.UUID() };
                        let is_match: bool =
                            unsafe { msg_send![&*c_uuid, isEqual: &*self.ivars().char_uuid] };
                        if is_match {
                            eprintln!("[ble-macos] Found layer characteristic, subscribing");
                            unsafe {
                                peripheral.setNotifyValue_forCharacteristic(true, c);
                                peripheral.readValueForCharacteristic(c);
                            }
                            let _ = self.ivars().tx.send(CbEvent::Connected);
                        }
                    }
                }
            }

            #[unsafe(method(peripheral:didUpdateValueForCharacteristic:error:))]
            fn did_update_value(
                &self,
                _peripheral: &CBPeripheral,
                characteristic: &CBCharacteristic,
                error: Option<&NSError>,
            ) {
                if let Some(e) = error {
                    eprintln!("[ble-macos] Read error: {e}");
                    return;
                }
                let value = unsafe { characteristic.value() };
                if let Some(data) = value {
                    let bytes = unsafe { data.as_bytes_unchecked() };
                    if let Some(&layer) = bytes.first() {
                        let _ = self.ivars().tx.send(CbEvent::ValueUpdated(layer));
                    }
                }
            }
        }
    );

    impl BleDelegate {
        fn new(
            tx: tokio::sync::mpsc::UnboundedSender<CbEvent>,
            device_name: String,
            service_uuid: Retained<CBUUID>,
            char_uuid: Retained<CBUUID>,
        ) -> Retained<Self> {
            let this = Self::alloc().set_ivars(DelegateIvars {
                tx,
                device_name,
                service_uuid,
                char_uuid,
                manager: std::sync::Mutex::new(None),
                peripheral: std::sync::Mutex::new(None),
            });
            unsafe { msg_send![super(this), init] }
        }

        fn find_connected_peripheral(&self, central: &CBCentralManager) {
            let service_array = unsafe { NSArray::arrayWithObject(&*self.ivars().service_uuid) };
            let peripherals =
                unsafe { central.retrieveConnectedPeripheralsWithServices(&*service_array) };

            eprintln!(
                "[ble-macos] Found {} connected peripheral(s) with layer service",
                peripherals.count()
            );

            for i in 0..peripherals.count() {
                let p = peripherals.objectAtIndex(i);
                let name = unsafe { p.name() };
                let name_str = name.as_ref().map(|n| n.to_string()).unwrap_or_default();
                eprintln!("[ble-macos]   - \"{}\"", name_str);

                if name_str == self.ivars().device_name {
                    eprintln!("[ble-macos] Found target, connecting...");
                    unsafe {
                        let delegate_obj: &ProtocolObject<dyn CBPeripheralDelegate> =
                            ProtocolObject::from_ref(self);
                        p.setDelegate(Some(delegate_obj));
                    }
                    self.ivars().peripheral.lock().unwrap().replace(p.clone());
                    unsafe {
                        central.connectPeripheral_options(&p, None);
                    }
                    return;
                }
            }

            let _ = self.ivars().tx.send(CbEvent::Error(format!(
                "\"{}\" not found among connected peripherals",
                self.ivars().device_name
            )));
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use windows::core::GUID;
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
        GattCommunicationStatus, GattValueChangedEventArgs,
    };
    use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothLEDevice};
    use windows::Devices::Enumeration::DeviceInformation;
    use windows::Foundation::TypedEventHandler;
    use windows::Storage::Streams::DataReader;

    const SERVICE_GUID: GUID = GUID::from_values(
        0x1fba28ce,
        0x85e4,
        0x4e3c,
        [0xb7, 0x61, 0x7d, 0x8b, 0x3a, 0x2c, 0x56, 0xe9],
    );
    const CHAR_GUID: GUID = GUID::from_values(
        0x2fba28ce,
        0x85e4,
        0x4e3c,
        [0xb7, 0x61, 0x7d, 0x8b, 0x3a, 0x2c, 0x56, 0xe9],
    );

    pub async fn run_session(
        app: &AppHandle,
        device_name: &str,
        control_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        let device = find_paired_device(device_name).await?;

        let services = device
            .GetGattServicesForUuidAsync(SERVICE_GUID)
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())?;

        if services.Status().map_err(|e| e.to_string())? != GattCommunicationStatus::Success {
            return Err("Failed to get GATT services".to_string());
        }

        let service_list = services.Services().map_err(|e| e.to_string())?;
        if service_list.Size().map_err(|e| e.to_string())? == 0 {
            return Err("Layer GATT service not found".to_string());
        }

        let service = service_list.GetAt(0).map_err(|e| e.to_string())?;
        let chars = service
            .GetCharacteristicsForUuidAsync(CHAR_GUID)
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())?;

        if chars.Status().map_err(|e| e.to_string())? != GattCommunicationStatus::Success {
            return Err("Failed to get characteristics".to_string());
        }

        let char_list = chars.Characteristics().map_err(|e| e.to_string())?;
        if char_list.Size().map_err(|e| e.to_string())? == 0 {
            return Err("Layer characteristic not found".to_string());
        }

        let characteristic = char_list.GetAt(0).map_err(|e| e.to_string())?;

        // Read initial value
        if let Ok(read_result) = characteristic
            .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
            .map_err(|e| e.to_string())?
            .await
        {
            if let Ok(buf) = read_result.Value() {
                if let Ok(reader) = DataReader::FromBuffer(&buf) {
                    if reader.UnconsumedBufferLength().unwrap_or(0) > 0 {
                        let layer = reader.ReadByte().unwrap_or(0);
                        eprintln!("[ble-win] Initial layer: {layer}");
                        let _ = app.emit("gatt-layer-changed", GattLayerEvent { layer });
                    }
                }
            }
        }

        // Subscribe to notifications
        characteristic
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())?;

        let app_clone = app.clone();
        let _token = characteristic
            .ValueChanged(&TypedEventHandler::new(
                move |_: &Option<GattCharacteristic>, args: &Option<GattValueChangedEventArgs>| {
                    if let Some(args) = args {
                        if let Ok(buf) = args.CharacteristicValue() {
                            if let Ok(reader) = DataReader::FromBuffer(&buf) {
                                if reader.UnconsumedBufferLength().unwrap_or(0) > 0 {
                                    if let Ok(layer) = reader.ReadByte() {
                                        eprintln!("[ble-win] Layer: {layer}");
                                        let _ = app_clone
                                            .emit("gatt-layer-changed", GattLayerEvent { layer });
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                },
            ))
            .map_err(|e| e.to_string())?;

        eprintln!("[ble-win] Subscribed to notifications");

        // Keep alive until disabled
        wait_for_disable(control_rx).await;
        Ok(())
    }

    async fn find_paired_device(device_name: &str) -> Result<BluetoothLEDevice, String> {
        let selector = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true)
            .map_err(|e| e.to_string())?;

        let devices = DeviceInformation::FindAllAsyncAqsFilter(&selector)
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())?;

        for i in 0..devices.Size().map_err(|e| e.to_string())? {
            let info = devices.GetAt(i).map_err(|e| e.to_string())?;
            let name = info.Name().map_err(|e| e.to_string())?.to_string();
            if name == device_name {
                let id = info.Id().map_err(|e| e.to_string())?;
                let device = BluetoothLEDevice::FromIdAsync(&id)
                    .map_err(|e| e.to_string())?
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(device);
            }
        }

        Err(format!(
            "Device \"{}\" not found among paired devices",
            device_name
        ))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use super::*;

    pub async fn run_session(
        _app: &AppHandle,
        _device_name: &str,
        control_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        eprintln!("[ble] BLE GATT not supported on this platform");
        wait_for_disable(control_rx).await;
        Ok(())
    }
}
