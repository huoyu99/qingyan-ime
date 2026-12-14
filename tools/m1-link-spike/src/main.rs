// M1 link spike only: prove sherpa-onnx (static MT) + wasapi + windows 0.62.2
// link together in one binary with crt-static. No recording, no model load.
fn main() {
    // Force the linker to keep sherpa-onnx native symbols.
    let _create = sherpa_onnx::OfflineRecognizer::create;
    let _vad_create = sherpa_onnx::VoiceActivityDetector::create;
    let config = sherpa_onnx::OfflineRecognizerConfig::default();
    println!("sherpa-onnx config default ok: {:?}", config.model_config.debug);

    // wasapi: COM init + default capture device enumeration (no capture).
    wasapi::initialize_mta().ok().expect("initialize_mta");
    let enumerator = wasapi::DeviceEnumerator::new().expect("DeviceEnumerator");
    match enumerator.get_default_device(wasapi::Direction::Capture) {
        Ok(device) => println!(
            "default capture device: {}",
            device.get_friendlyname().unwrap_or_else(|_| "<unknown>".into())
        ),
        Err(e) => println!("no default capture device (link still ok): {e}"),
    }
    let fmt = wasapi::WaveFormat::new(32, 32, wasapi::SampleType::Float, 16000, 1, None);
    println!("wasapi format ok: {} Hz, {} ch", fmt.get_samplespersec(), fmt.get_nchannels());
    println!("M1 LINK SPIKE OK");
}
