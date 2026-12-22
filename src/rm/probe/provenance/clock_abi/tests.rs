use super::*;

// Synthetic SysV call sites, separated by padding and linked with rel32.
// No instructions from the test image are executed.
fn image(helper: usize, dispatcher: usize) -> Vec<u8> {
    fn link(code: &mut Vec<u8>, destination: usize) {
        let delta = destination as i32 - code.len() as i32 - 4;
        code.extend(delta.to_le_bytes());
    }
    let mut code = vec![];
    code.extend(GROUP);
    code.extend((-2208i32).to_le_bytes());
    code.extend([0x48, 0x8d, 0x95]);
    code.extend((-2216i32).to_le_bytes());
    code.extend([0x4c, 0x89, 0xee, 0x48, 0x89, 0xdf, 0x4c, 0x89, 0xf9, 0xe8]);
    link(&mut code, helper);
    code.extend([0x41, 0x89, 0xc4, 0x85, 0xc0, 0x0f, 0x85]);
    link(&mut code, 180);
    code.extend([0x45, 0x85, 0xf6, 0x0f, 0x94, 0xc0, 0x38, 0x85]);
    code.extend((-2195i32).to_le_bytes());
    code.extend([0x74, 80, 0x48, 0x83, 0xec, 8, 0x48, 0x8b, 0x7b, 0x10, 0xb9]);
    code.extend(0x2080d01cu32.to_le_bytes());
    code.extend([0x4d, 0x89, 0xf8, 0x88, 0x85]);
    code.extend((-2195i32).to_le_bytes());
    code.extend([
        0x48, 0x8d, 5, 0, 0, 0, 0, 0x41, 0xb9, 0x3c, 8, 0, 0, 0x41, 0xbc, 0xe7, 3, 0, 0, 0x8b, 0x95,
    ]);
    code.extend((-2216i32).to_le_bytes());
    code.extend([0x8b, 0xb0, 0x8c, 0, 0, 0, 0x6a, 0, 0xe8]);
    link(&mut code, dispatcher);
    code.resize(helper, 0x90);
    code.extend([
        0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x49, 0x89, 0xce,
    ]);
    code.extend(INFO);
    code.extend((-12400i32).to_le_bytes());
    code.extend([
        0xb9, 0x19, 0x90, 0x80, 0x20, 0x41, 0x8b, 0xb7, 0x8c, 0, 0, 0, 0x6a, 0, 0x8b, 0x13, 0xe8,
    ]);
    link(&mut code, dispatcher);
    code.extend(GET);
    code.extend((-12396i32).to_le_bytes());
    code.extend([
        0x48, 0x83, 0xec, 8, 0xb9, 0x1b, 0x90, 0x80, 0x20, 0x41, 0xb9, 0x3c, 8, 0, 0, 0x4d, 0x89,
        0xf0, 0x41, 0xbc, 0xe7, 3, 0, 0, 0x41, 0x89, 0x46, 4, 0x41, 0x8b, 0xb7, 0x8c, 0, 0, 0,
        0x6a, 0, 0x49, 0x8b, 0x7d, 0x10, 0x8b, 0x13, 0xe8,
    ]);
    link(&mut code, dispatcher);
    code.resize(dispatcher, 0x90);
    code.extend(DISPATCH);
    code.extend(FORWARD);
    code
}

#[test]
fn different_code_lengths_and_call_locations_are_accepted() {
    for (helper, dispatch) in [(200, 400), (624, 1200)] {
        let mut code = image(helper, dispatch);
        assert!(recognized(&code));
        code.splice(..0, [0x90; 37]);
        assert!(recognized(&code));
    }
}

#[test]
fn disconnected_commands_and_wrong_payloads_are_rejected() {
    let code = image(200, 400);
    // Helper and dispatcher calls, branch, SET command, buffer, length,
    // INFO length, mask source, GET command and length, dispatcher forwarding.
    for at in [24, 34, 62, 68, 85, 109, 213, 247, 256, 262, 404, 420] {
        let mut bad = code.clone();
        bad[at] ^= 1;
        assert!(!recognized(&bad), "mutation at {at}");
    }
    for end in 0..code.len() {
        assert!(!recognized(&code[..end]));
    }
}
