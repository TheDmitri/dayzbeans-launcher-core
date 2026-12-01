//! Ported from `src/electron/local-servers/server-process-parse.spec.ts` —
//! same vectors, same assertions.

use launcher_core::localservers::*;

#[test]
fn reads_pids_from_tasklist_csv() {
    let out = "\"DayZServer_x64.exe\",\"4120\",\"Console\",\"1\",\"1,204,332 K\"\r\n\"DayZServer_x64.exe\",\"88\",\"Console\",\"1\",\"900 K\"\r\n";
    assert_eq!(parse_tasklist_pids(out), vec![4120, 88]);
}

#[test]
fn localized_no_tasks_notice_is_no_pids() {
    assert_eq!(
        parse_tasklist_pids("INFORMATION : aucune tâche en service ne correspond aux critères spécifiés.\r\n"),
        Vec::<u32>::new()
    );
}

#[test]
fn pid_key_independent_of_order_and_repeats() {
    assert_eq!(pid_key_of(vec![88, 4120, 88]), pid_key_of(vec![4120, 88]));
    assert_eq!(pid_key_of(vec![]), "");
}

#[test]
fn splits_windows_command_line_with_quoted_paths_and_mod_list() {
    let argv = tokenize_command_line(
        "\"C:\\Program Files (x86)\\Steam\\steamapps\\common\\DayZServer\\DayZServer_x64.exe\" -config=serverDZ.cfg \
        -port=2402 \"-profiles=C:\\DayZ Profiles\" -mod=\"@CF;@VPPAdminTools;@jp_client\" -serverMod=@ServerOnly -dologs",
    );
    assert_eq!(argv[0], "C:\\Program Files (x86)\\Steam\\steamapps\\common\\DayZServer\\DayZServer_x64.exe");
    assert!(argv.contains(&"-profiles=C:\\DayZ Profiles".to_string()));
    let args = read_server_args(&argv);
    assert_eq!(args.game_port, 2402);
    assert_eq!(args.config_path.as_deref(), Some("serverDZ.cfg"));
    assert_eq!(args.mod_entries, vec!["@CF", "@VPPAdminTools", "@jp_client"]);
}

#[test]
fn reads_linux_argv_keys_any_case_defaults_port() {
    let args = read_server_args(&[
        "./DayZServer".into(),
        "-Config=cfg/serverDZ.cfg".into(),
        "-MOD=@1559212036;@1564026768;".into(),
        "-freezecheck".into(),
    ]);
    assert_eq!(args.game_port, DEFAULT_GAME_PORT);
    assert_eq!(args.config_path.as_deref(), Some("cfg/serverDZ.cfg"));
    assert_eq!(args.mod_entries, vec!["@1559212036", "@1564026768"]);
}

#[test]
fn ignores_out_of_range_port() {
    assert_eq!(read_server_args(&["-port=70000".into()]).game_port, DEFAULT_GAME_PORT);
    assert_eq!(read_server_args(&["-port=abc".into()]).game_port, DEFAULT_GAME_PORT);
}

const CFG: &str = concat!(
    "hostname = \"My Test Server | Chernarus [3PP]\";   // Server name\r\n",
    "password = \"hunter22\";            // Password to connect\r\n",
    "passwordAdmin = \"changeme-admin\";\r\n",
    "maxPlayers = 50;\r\n",
    "/* steamQueryPort = 9999; */\r\n",
    "steamQueryPort = 2305; // Steam query port\r\n",
);

#[test]
fn reads_query_port_name_player_limit_ignoring_comments() {
    let s = parse_server_config(CFG);
    assert_eq!(s.steam_query_port, Some(2305));
    assert_eq!(s.hostname.as_deref(), Some("My Test Server | Chernarus [3PP]"));
    assert_eq!(s.max_players, Some(50));
}

#[test]
fn says_password_set_without_returning_it() {
    let s = parse_server_config(CFG);
    assert!(s.has_password);
    let json = serde_json::to_string(&s).unwrap();
    assert!(!json.contains("hunter22"));
    assert!(!parse_server_config("password = \"\";").has_password);
}

#[test]
fn query_port_unset_when_config_has_none() {
    assert_eq!(parse_server_config("hostname = \"x\";").steam_query_port, None);
}

#[test]
fn reads_workshop_id_from_meta_or_folder() {
    assert_eq!(
        parse_published_id("protocol = 1;\npublishedid = 1559212036;\nname = \"CF\";"),
        Some(1559212036)
    );
    assert_eq!(parse_published_id("publishedid = 0;"), None);
    assert_eq!(parse_published_id("name = \"local\";"), None);
    assert_eq!(workshop_id_from_folder_name("@1559212036"), Some(1559212036));
    assert_eq!(workshop_id_from_folder_name("@jp_client"), None);
}

#[test]
fn reads_display_name_from_mod_cpp() {
    assert_eq!(parse_mod_display_name("name = \"JP Client\";\npicture = \"x\";"), Some("JP Client".into()));
    assert_eq!(parse_mod_display_name("picture = \"x\";"), None);
}

#[test]
fn link_names_cannot_escape_folder() {
    assert_eq!(local_mod_link_name("@jp_client"), "@dzbl_local_jp_client");
    assert_eq!(local_mod_link_name("@../../etc"), "@dzbl_local_______etc");
    assert_eq!(local_mod_link_name("@My Mod (v2)"), "@dzbl_local_My_Mod__v2_");
}

#[test]
fn recognises_experimental_install_folder() {
    assert!(is_experimental_server_path("/home/me/.steam/steam/steamapps/common/DayZ Server Exp/DayZServer"));
    assert!(!is_experimental_server_path("C:\\Steam\\steamapps\\common\\DayZServer\\DayZServer_x64.exe"));
}

#[test]
fn candidate_ports_hint_first_then_conventions() {
    assert_eq!(candidate_query_ports(2302, Some(2310)), vec![2310, 2303, 2305, 27016, 2304]);
    assert_eq!(candidate_query_ports(2302, None), vec![2303, 2305, 27016, 2304]);
    assert_eq!(candidate_query_ports(2402, Some(2402)), vec![2403, 2405, 27116, 2404, 27016]);
    // Every game_port + offset overflows u16 here: only the Steam default is left.
    assert_eq!(candidate_query_ports(65535, None), vec![27016]);
    assert!(candidate_query_ports(2302, Some(9999)).len() <= MAX_ADDRESS_QUERY_PORTS);
}

#[test]
fn computes_broadcast_and_subnet() {
    assert_eq!(broadcast_address("192.168.1.42", "255.255.255.0").as_deref(), Some("192.168.1.255"));
    assert_eq!(broadcast_address("10.1.2.3", "255.255.0.0").as_deref(), Some("10.1.255.255"));
    assert_eq!(broadcast_address("10.0.0.1", "255.255.255.255"), None);
    assert_eq!(broadcast_address("10.0.0.1", "0.0.0.0"), None);
    assert!(!in_subnet("8.8.8.8", "10.0.0.1", "0.0.0.0"));
    assert!(in_subnet("192.168.1.7", "192.168.1.42", "255.255.255.0"));
    assert!(!in_subnet("192.168.2.7", "192.168.1.42", "255.255.255.0"));
}

#[test]
fn accepts_only_private_ranges_for_lan_scan() {
    for ip in ["10.0.0.5", "172.16.4.1", "172.31.0.1", "192.168.1.42", "169.254.3.3"] {
        assert!(is_private_ipv4(ip), "{ip}");
    }
    for ip in ["8.8.8.8", "172.32.0.1", "203.0.113.50", "nope"] {
        assert!(!is_private_ipv4(ip), "{ip}");
    }
}

#[test]
fn refuses_addresses_lookup_must_never_send_to() {
    assert!(is_queryable_ipv4("203.0.113.50"));
    assert!(is_queryable_ipv4("127.0.0.1"));
    for ip in ["0.0.0.0", "255.255.255.255", "224.0.0.1", "239.255.255.250", "192.168.1.255", "1.2.3"] {
        assert!(!is_queryable_ipv4(ip), "{ip}");
    }
}

