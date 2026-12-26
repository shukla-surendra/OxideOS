//! The keyboard as XKB describes it: US layout. Programs get this text and work
//! out themselves what a key means.

use alloc::string::String;
use core::fmt::Write;

/// Key (Linux's number) and its symbols, plain and with Shift.
const KEYS: &[(u8, &str)] = &[
    (1, "Escape"), (2, "1, exclam"), (3, "2, at"), (4, "3, numbersign"), (5, "4, dollar"), (6, "5, percent"),
    (7, "6, asciicircum"), (8, "7, ampersand"), (9, "8, asterisk"), (10, "9, parenleft"), (11, "0, parenright"),
    (12, "minus, underscore"), (13, "equal, plus"), (14, "BackSpace"), (15, "Tab, ISO_Left_Tab"),
    (16, "q, Q"), (17, "w, W"), (18, "e, E"), (19, "r, R"), (20, "t, T"), (21, "y, Y"), (22, "u, U"), (23, "i, I"),
    (24, "o, O"), (25, "p, P"), (26, "bracketleft, braceleft"), (27, "bracketright, braceright"), (28, "Return"),
    (29, "Control_L"), (30, "a, A"), (31, "s, S"), (32, "d, D"), (33, "f, F"), (34, "g, G"), (35, "h, H"),
    (36, "j, J"), (37, "k, K"), (38, "l, L"), (39, "semicolon, colon"), (40, "apostrophe, quotedbl"),
    (41, "grave, asciitilde"), (42, "Shift_L"), (43, "backslash, bar"), (44, "z, Z"), (45, "x, X"), (46, "c, C"),
    (47, "v, V"), (48, "b, B"), (49, "n, N"), (50, "m, M"), (51, "comma, less"), (52, "period, greater"),
    (53, "slash, question"), (54, "Shift_R"), (55, "KP_Multiply"), (56, "Alt_L"), (57, "space"), (58, "Caps_Lock"),
    (59, "F1"), (60, "F2"), (61, "F3"), (62, "F4"), (63, "F5"), (64, "F6"), (65, "F7"), (66, "F8"), (67, "F9"),
    (68, "F10"), (69, "Num_Lock"), (70, "Scroll_Lock"), (71, "KP_Home, KP_7"), (72, "KP_Up, KP_8"),
    (73, "KP_Prior, KP_9"), (74, "KP_Subtract"), (75, "KP_Left, KP_4"), (76, "KP_Begin, KP_5"),
    (77, "KP_Right, KP_6"), (78, "KP_Add"), (79, "KP_End, KP_1"), (80, "KP_Down, KP_2"), (81, "KP_Next, KP_3"),
    (82, "KP_Insert, KP_0"), (83, "KP_Delete, KP_Decimal"), (86, "less, greater"), (87, "F11"), (88, "F12"),
    (96, "KP_Enter"), (97, "Control_R"), (98, "KP_Divide"), (99, "Print"), (100, "Alt_R"), (102, "Home"),
    (103, "Up"), (104, "Prior"), (105, "Left"), (106, "Right"), (107, "End"), (108, "Down"), (109, "Next"),
    (110, "Insert"), (111, "Delete"), (125, "Super_L"), (126, "Super_R"), (127, "Menu"),
];

/// The bits are fixed: Shift, Lock, Control, Mod1 to Mod5.
const MODIFIERS: &[(&str, &[u8])] = &[
    ("Shift", &[42, 54]), ("Lock", &[58]), ("Control", &[29, 97]),
    ("Mod1", &[56, 100]), ("Mod2", &[69]), ("Mod4", &[125, 126]),
];

const TYPES_AND_ACTIONS: &str = r#"};
xkb_types "oxide" {
  virtual_modifiers NumLock;
  type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "Any"; };
  type "TWO_LEVEL" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Shift"; };
  type "ALPHABETIC" { modifiers = Shift+Lock; map[Shift] = Level2; map[Lock] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Caps"; };
  type "KEYPAD" { modifiers = Shift+NumLock; map[Shift] = Level2; map[NumLock] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Number"; };
};
xkb_compatibility "oxide" {
  virtual_modifiers NumLock,Alt,Super;
  interpret.useModMapMods = AnyLevel;
  interpret.repeat = False;
  interpret Num_Lock+AnyOf(all) { virtualModifier = NumLock; action = LockMods(modifiers=NumLock); };
  interpret Alt_L+AnyOf(all) { virtualModifier = Alt; action = SetMods(modifiers=modMapMods,clearLocks); };
  interpret Alt_R+AnyOf(all) { virtualModifier = Alt; action = SetMods(modifiers=modMapMods,clearLocks); };
  interpret Super_L+AnyOf(all) { virtualModifier = Super; action = SetMods(modifiers=modMapMods,clearLocks); };
  interpret Super_R+AnyOf(all) { virtualModifier = Super; action = SetMods(modifiers=modMapMods,clearLocks); };
  interpret Caps_Lock+AnyOfOrNone(all) { action = LockMods(modifiers=Lock); };
  interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); };
  indicator "Caps Lock" { whichModState = locked; modifiers = Lock; };
  indicator "Num Lock" { whichModState = locked; modifiers = NumLock; };
};
xkb_symbols "oxide" {
  name[group1] = "English (US)";
"#;

pub fn text() -> String {
    let mut s = String::from("xkb_keymap {\nxkb_keycodes \"oxide\" {\n  minimum = 8;\n  maximum = 255;\n");
    // XKB counts 8 higher than Linux.
    for (key, _) in KEYS { let _ = writeln!(s, "  <I{0}> = {0};", *key as u32 + 8); }
    s.push_str("  indicator 1 = \"Caps Lock\";\n  indicator 2 = \"Num Lock\";\n");
    s.push_str(TYPES_AND_ACTIONS);
    for (key, symbols) in KEYS { let _ = writeln!(s, "  key <I{}> {{ [ {symbols} ] }};", *key as u32 + 8); }
    for (name, keys) in MODIFIERS {
        for key in *keys { let _ = writeln!(s, "  modifier_map {name} {{ <I{}> }};", *key as u32 + 8); }
    }
    s.push_str("};\n};\n");
    s
}
