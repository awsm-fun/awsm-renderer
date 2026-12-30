//! The project's colour LUTs, by asset id: the `.cube` file as it was imported
//! (Save and export write it, a load reads it back) and the LUT read from it,
//! which `settings_sync` gives to the renderer.

use std::cell::RefCell;
use std::collections::HashMap;

use awsm_renderer::color_lut::{ColorLut, ColorLutError};
use awsm_renderer_editor_protocol::AssetId;

thread_local! {
    static LUTS: RefCell<HashMap<AssetId, (Vec<u8>, ColorLut)>> = RefCell::new(HashMap::new());
}

/// Reads a `.cube` file and keeps it. Nothing is kept when it is not a 3D LUT.
pub fn store(id: AssetId, file: Vec<u8>) -> Result<(), ColorLutError> {
    let lut = ColorLut::from_cube(&String::from_utf8_lossy(&file))?;
    LUTS.with(|luts| luts.borrow_mut().insert(id, (file, lut)));
    Ok(())
}

pub fn lut(id: AssetId) -> Option<ColorLut> {
    LUTS.with(|luts| luts.borrow().get(&id).map(|(_, lut)| lut.clone()))
}

pub fn file(id: AssetId) -> Option<Vec<u8>> {
    LUTS.with(|luts| luts.borrow().get(&id).map(|(file, _)| file.clone()))
}

pub fn contains(id: AssetId) -> bool {
    LUTS.with(|luts| luts.borrow().contains_key(&id))
}

/// Drops them all, as a page that was just opened has none. Only for the
/// `VerifyRoundtrip` self-test.
pub fn clear() {
    LUTS.with(|luts| luts.borrow_mut().clear());
}
