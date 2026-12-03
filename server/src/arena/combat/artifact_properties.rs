/// Mandatory properties of the templates the generated combat tables do not carry:
/// the 15 jewellery templates (rings, type 10; necklaces, type 11) whose APK
/// definition authors `mandatory_properties`.
///
/// `gamedata::mandatory_properties` only reads the weapon/armour/shield tables, so
/// before report #709 only Warlock's Ring (handled here by hand) reached the arena
/// with its properties; Master Ring of Shock, Band of the Wraith, Ring of Dremora
/// and the rest arrived as bare rings. The client installs a template's mandatory
/// properties into the item's property list for every item type
/// (`Item$$SetupDefaultProperties@0x1f2bae0` -> `Item$$AddProperty@0x1f2d200`).
///
/// Generated from `server/data/mandatory_property_templates.json` (APK
/// `*TemplateList`), mirrored in `artifact_mandatory_properties_source.json`; both
/// are cross-checked by the tests below. The list mixes ENCHANTING-family
/// properties (Absorb Magicka, Physical Opportunist, ...) with GRADING-list rank
/// bonuses (`FireballBonusRanks`, ...): `loadout` applies the first through
/// `apply_enchant` and folds the second into the ability bonus ranks.
pub fn mandatory_properties(template_uuid: &str) -> &'static [(&'static str, u8)] {
    match template_uuid {
        // Grand Inquisitor's Ring (ring)
        "01f4a08e-ffd7-45eb-8a65-0a4ca6d0b7fd" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 10),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 10),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 10),
            ("7f66e203-4e89-47fc-8287-7e27590ad673", 1),
            ("f3adab07-7e2c-43a9-855e-66c1f4511a4c", 1),
            ("2af1fd3a-e7b4-488f-a15b-09243e1958e3", 1),
        ],
        // Ring of Namira (ring)
        "05862206-b6db-4cd4-9f7a-ed2e03fc90af" => &[
            ("3335b921-b380-4144-8414-06832e29b011", 3),
            ("9ad367ca-794b-46d8-a098-c3bd4afe262f", 0),
        ],
        // Warlock's Ring (ring)
        "23607f09-a103-4ed3-a0de-33e0498f8018" => &[
            ("874f28f1-cdc3-4af5-af4e-4e4d0e2a4969", 7),
            ("8a107a03-26ed-4ea9-97ac-e7f44c2bb5d3", 5),
            ("18ef65f2-7585-401b-b7a4-3fe66a830721", 5),
            ("7ea448a6-0415-461f-8ef8-2cec9f5004f9", 5),
            ("5665da58-5fce-4b5e-863d-0395afdf3554", 5),
        ],
        // Crimson Kiss (ring)
        "32b64e57-98c4-4b28-a654-9b7539da490a" => &[
            ("b442ea19-02cb-4825-aa13-2f2f14ccd338", 1),
            ("fe2923dc-1869-40bf-800b-203a456d0f44", 1),
            ("0e570b97-87ba-4967-a7fa-cf51f40065fb", 1),
        ],
        // Ring of Searing (ring)
        "3833ad47-86c6-427a-b30e-8d3e1f27b1d7" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 8),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 8),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 8),
            ("7f66e203-4e89-47fc-8287-7e27590ad673", 1),
            ("6bc19568-2f76-4c0e-8482-dee16629dc5b", 1),
            ("f17be1d9-1c1e-4510-8514-3d108b92220f", 1),
        ],
        // Amulet of Mara (necklace)
        "43ec840f-f24f-4e84-8201-6c70885c14f6" => &[
            ("360e3a3b-307f-401a-b357-e674d01dc834", 1),
            ("ff35b37f-7bc3-455f-81d7-3a2b60417ab5", 2),
            ("0e570b97-87ba-4967-a7fa-cf51f40065fb", 2),
        ],
        // Ring of Preservation (ring)
        "4add8afb-bfb4-4022-8681-c226ec05c0de" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 10),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 10),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 10),
            ("40215e5f-767a-45b8-bf92-9012f66217bb", 1),
            ("2dc15011-e900-43dc-ab15-74dcbb76c85e", 1),
            ("611e1d55-8b23-4b4c-9db1-27532e83cbd0", 1),
        ],
        // Sparkling Gold Sapphire Necklace (necklace)
        "52739560-b5f0-4a33-82ef-907ee227ba73" => &[
            ("ff35b37f-7bc3-455f-81d7-3a2b60417ab5", 1),
            ("0f7b4dcc-da92-4133-b716-b06a1afd6aaa", 1),
        ],
        // Lesser Ring of Preservation (ring)
        "591fad86-0cef-4e8e-aed1-990f8eaa8571" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 8),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 8),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 8),
            ("40215e5f-767a-45b8-bf92-9012f66217bb", 1),
            ("2dc15011-e900-43dc-ab15-74dcbb76c85e", 1),
            ("611e1d55-8b23-4b4c-9db1-27532e83cbd0", 1),
        ],
        // Band of the Wraith (ring)
        "5a67da20-ddaa-4468-9b93-a4e60320f95c" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 10),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 10),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 10),
            ("d5676014-c4f7-4da6-a6e7-3a5e3d495da9", 1),
            ("f3adab07-7e2c-43a9-855e-66c1f4511a4c", 1),
            ("8e9928a8-4793-4e15-ae24-91c41aebad9c", 1),
        ],
        // Ring of Cinders (ring)
        "81d242e6-de85-4960-9ce9-8bfa75b85730" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 10),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 10),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 10),
            ("7f66e203-4e89-47fc-8287-7e27590ad673", 1),
            ("6bc19568-2f76-4c0e-8482-dee16629dc5b", 1),
            ("f17be1d9-1c1e-4510-8514-3d108b92220f", 1),
        ],
        // Master Ring of Shock (ring)
        "85c44edf-2fc6-4b4d-b8a9-3340f127f9f0" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 10),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 10),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 10),
            ("fe2923dc-1869-40bf-800b-203a456d0f44", 1),
            ("6d4e4437-3448-4a61-98e8-12a7e6850c8c", 1),
            ("2af1fd3a-e7b4-488f-a15b-09243e1958e3", 1),
        ],
        // Ring of Dremora (ring)
        "a948c18d-9895-44fe-afd7-0dcb8789d41e" => &[
            ("7f66e203-4e89-47fc-8287-7e27590ad673", 1),
            ("6bc19568-2f76-4c0e-8482-dee16629dc5b", 1),
            ("f17be1d9-1c1e-4510-8514-3d108b92220f", 1),
        ],
        // Jailmaster's Ring (ring)
        "bad8c999-7ec2-4e12-b64a-ca232b88e7f3" => &[
            ("94aa3774-cd7e-400c-9d17-a4652fb88a93", 8),
            ("1d85511d-66bf-46ad-87b5-bd7a115afafd", 8),
            ("8fd72d41-3e82-4865-b49e-b576b8384aa9", 8),
            ("7f66e203-4e89-47fc-8287-7e27590ad673", 1),
            ("f3adab07-7e2c-43a9-855e-66c1f4511a4c", 1),
            ("2af1fd3a-e7b4-488f-a15b-09243e1958e3", 1),
        ],
        // Cascadia (ring)
        "f5a6289a-ecdf-4d8d-9f17-eb695231bdf1" => &[
            ("9ec3bb8a-050a-4b4e-ae82-c1b570b49278", 1),
            ("40215e5f-767a-45b8-bf92-9012f66217bb", 1),
            ("6c6d9c5d-814a-42aa-948b-c6210311c3da", 1),
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::mandatory_properties;

    const SOURCE: &str = include_str!("../../../data/artifact_mandatory_properties_source.json");

    #[test]
    fn handwritten_artifact_properties_match_committed_source() {
        let source: BTreeMap<String, Vec<(String, u8)>> = serde_json::from_str(SOURCE).unwrap();
        assert_eq!(source.len(), 15);
        for (template_uuid, expected) in source {
            let got: Vec<_> = mandatory_properties(&template_uuid)
                .iter()
                .map(|(property_uuid, tier)| ((*property_uuid).to_string(), *tier))
                .collect();
            assert_eq!(got, expected, "{template_uuid}");
        }
    }

    /// Identity test against the independently generated template list
    /// (`mandatory_property_templates.json`, APK `*TemplateList`): every jewellery
    /// template (type 10 ring, 11 necklace) with mandatory properties is here with
    /// the same properties, and none of them is also in the generated combat tables
    /// (which would apply it twice).
    #[test]
    fn every_fixed_jewellery_template_is_covered() {
        let raw: serde_json::Value = serde_json::from_str(include_str!(
            "../../../data/mandatory_property_templates.json"
        ))
        .unwrap();
        let mut checked = Vec::new();
        for (uuid, t) in raw["templates"].as_object().unwrap() {
            if !matches!(t["type"].as_u64(), Some(10 | 11)) {
                continue;
            }
            let want: Vec<(String, u8)> = t["mandatoryProperties"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    (
                        p[0].as_str().unwrap().to_string(),
                        p[1].as_u64().unwrap() as u8,
                    )
                })
                .collect();
            let got: Vec<(String, u8)> = mandatory_properties(uuid)
                .iter()
                .map(|(p, tier)| ((*p).to_string(), *tier))
                .collect();
            assert_eq!(got, want, "{} ({uuid})", t["name"]);
            assert!(
                super::super::gamedata::mandatory_properties(uuid).is_empty(),
                "{uuid} would be applied twice"
            );
            checked.push(t["name"].as_str().unwrap().to_string());
        }
        assert_eq!(checked.len(), 15, "{checked:?}");
    }

    #[test]
    fn unknown_template_has_no_handwritten_properties() {
        assert!(mandatory_properties("09aa3390-8f42-4cd5-a88c-5c94d5e1dd29").is_empty());
    }
}
