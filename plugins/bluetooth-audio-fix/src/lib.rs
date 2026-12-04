use std::cell::RefCell;

use sunbird::plugin::tweaks::{
   Held,
   take,
};
use sunbird_sdk::Tweak;

thread_local! {
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

struct BluetoothAudioFix;

#[sunbird_sdk::plugin(
   platform: ["android"],
   grants: [],
   description: "Keeps Discord from requesting Android communication mode. Enable before joining a call. Your headset microphone may be unavailable.",
   enabled: false,
   version: "0.1.0",
   author: "saboooor",
)]
impl Plugin for BluetoothAudioFix {
   async fn init() -> Result<(), String> {
      let held = take(Tweak::BluetoothAudioFix.name())
         .map_err(|err| format!("Bluetooth audio fix is unavailable: {}", err.name()))?;
      HELD.set(Some(held));
      Ok(())
   }
}
