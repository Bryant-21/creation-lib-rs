use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;
use serde_json::Number;

use super::model::{EnumDef, GameSchema, RecordSpec};
use crate::error::{EspError, EspResult};

pub const SUPPORTED_GAMES: [&str; 7] = ["fo4", "starfield", "fo76", "skyrimse", "oblivion", "fnv", "fo3"];

const EXTENDS: [(&str, &str); 2] = [("fnv", "fo3"), ("fo76", "fo4")];

#[derive(Deserialize)]
struct EmbeddedSchema {
    #[serde(default)]
    header_version: f64,
    #[serde(default)]
    localized_support: bool,
    #[serde(default)]
    records: Vec<RecordSpec>,
    #[serde(default)]
    enums: Vec<EmbeddedEnum>,
}

#[derive(Deserialize)]
struct EmbeddedRow {
    value: Number,
    #[serde(default)]
    id: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct EmbeddedEnum {
    id: String,
    #[serde(default)]
    values: Vec<EmbeddedRow>,
    #[serde(default)]
    labels: Vec<EmbeddedRow>,
    #[serde(default)]
    aliases: Vec<(String, String)>,
    #[serde(default = "scoped")]
    scope: String,
    #[serde(default = "enum_kind")]
    storage_kind: String,
    #[serde(default = "four")]
    byte_width: u32,
    #[serde(default)]
    default_value: Option<Number>,
}

fn scoped() -> String {
    "scoped".into()
}
fn enum_kind() -> String {
    "enum".into()
}
fn four() -> u32 {
    4
}

impl From<EmbeddedEnum> for EnumDef {
    fn from(raw: EmbeddedEnum) -> Self {
        EnumDef {
            name: raw.id.clone(),
            id: raw.id,
            values: raw.values.into_iter().map(|r| (r.value, r.id)).collect(),
            labels: raw.labels.into_iter().map(|r| (r.value, r.label)).collect(),
            aliases: raw.aliases,
            scope: raw.scope,
            storage_kind: raw.storage_kind,
            byte_width: raw.byte_width,
            default_value: raw.default_value,
        }
    }
}

fn unknown_game(game: &str) -> EspError {
    let supported = SUPPORTED_GAMES.map(|g| format!("'{g}'")).join(", ");
    EspError::value(format!("Unknown game '{game}'; supported: ({supported})"))
}

fn parse_embedded(game: &str) -> EspResult<EmbeddedSchema> {
    let json = esp_schema::schema_json_for_game(game).ok_or_else(|| unknown_game(game))?;
    serde_json::from_str(json).map_err(|err| EspError::value(format!("embedded {game} schema: {err}")))
}

fn record_order(game: &str) -> Vec<&'static str> {
    RECORD_ORDER
        .iter()
        .find(|(g, _)| *g == game)
        .map_or_else(Vec::new, |(_, sigs)| sigs.split(' ').collect())
}

fn build(game: &str) -> EspResult<GameSchema> {
    let embedded = parse_embedded(game)?;
    // The embedded records are already chain-flattened; only enums need the parent merge.
    let mut enums: BTreeMap<String, EnumDef> = BTreeMap::new();
    if let Some((_, parent)) = EXTENDS.iter().find(|(child, _)| *child == game) {
        for def in parse_embedded(parent)?.enums {
            enums.insert(def.id.clone(), def.into());
        }
    }
    for def in embedded.enums {
        enums.insert(def.id.clone(), def.into());
    }

    let mut by_sig: HashMap<String, RecordSpec> =
        embedded.records.into_iter().map(|r| (r.sig.clone(), r)).collect();
    let mut records: Vec<RecordSpec> = record_order(game).into_iter().filter_map(|sig| by_sig.remove(sig)).collect();
    let mut leftover: Vec<RecordSpec> = by_sig.into_values().collect();
    leftover.sort_by(|a, b| a.sig.cmp(&b.sig));
    records.extend(leftover);

    let record_index = records.iter().enumerate().map(|(i, r)| (r.sig.clone(), i)).collect();
    Ok(GameSchema {
        game: game.to_string(),
        records,
        header_version: embedded.header_version,
        localized_support: embedded.localized_support,
        enums,
        record_index,
    })
}

/// Cached per game; `game` must be exactly one of `SUPPORTED_GAMES`.
pub fn get_schema(game: &str) -> EspResult<Arc<GameSchema>> {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Arc<GameSchema>>>> = OnceLock::new();
    let name = *SUPPORTED_GAMES.iter().find(|g| **g == game).ok_or_else(|| unknown_game(game))?;
    let mut cache = CACHE.get_or_init(Default::default).lock().expect("schema cache poisoned");
    if let Some(hit) = cache.get(name) {
        return Ok(hit.clone());
    }
    let schema = Arc::new(build(name)?);
    cache.insert(name, schema.clone());
    Ok(schema)
}

/// Python `get_schema().records` insertion order per game (the embedded JSON is sorted by id).
const RECORD_ORDER: [(&str, &str); 7] = [
    ("fo4", "TES4 AACT ACHR ACTI ADDN AECH ALCH AMDL AMMO ANIO AORU ARMA ARMO ARTO ASPC ASTP AVIF BNDS BOOK BPTD CAMS CELL CLAS CLFM CLMT CMPO COBJ COLL CONT CPTH CSTY DEBR DFOB DIAL DLBR DLVW DMGT DOBJ DOOR DUAL ECZN EFSH ENCH EQUP EXPL EYES FACT FLOR FLST FSTP FSTS FURN GDRY GLOB GMST GRAS HAZD HDPT IDLE IDLM IMAD IMGS INFO INGR INNR IPCT IPDS KEYM KSSM KYWD LAND LAYR LCRT LCTN LENS LGTM LIGH LSCR LTEX LVLI LVLN LVSP MATO MATT MESG MGEF MISC MOVT MSTT MSWP MUSC MUST NAVI NAVM NOCM NOTE NPC_ OMOD OTFT OVIS PACK PARW PBAR PBEA PCON PERK PFLA PGRE PHZD PKIN PLYR PMIS PROJ QUST RACE REFR REGN RELA REVB RFCT RFGP SCCO SCEN SCOL SCSN SMBN SMEN SMQN SNCT SNDR SOPM SOUN SPEL SPGD STAG STAT TACT TERM TREE TRNS TXST VTYP WATR WEAP WRLD WTHR ZOOM"),
    ("starfield", "TES4 AACT AAMD AAPD ACHR ACTI ADDN AFFE ALCH AMBS AMDL AMMO ANIO AOPF AOPS AORU ARMA ARMO ARTO ASPC ASTP ATMO AVIF AVMD BIOM BMMO BMOD BNDS BOOK BPTD CAMS CELL CHAL CLAS CLDF CLFM CLMT CNDF COBJ COLL CONT CPTH CSTY CUR3 CURV DEBR DFOB DIAL DLBR DLVW DMGT DOBJ DOOR DUAL EFSH EFSQ ENCH EQUP EXPL EYES FACT FFKW FLOR FLST FOGV FORC FSTP FSTS FURN FXPD GBFM GBFT GCVR GLOB GMST GPOF GPOG GRAS GWED HAZD HDPT IDLE IDLM IMAD IMGS INFO INGR INNR IPCT IPDS IRES KEYM KSSM KYWD LAYR LCRT LCTN LENS LGDI LGTM LIGH LMSW LSCR LTEX LVLB LVLI LVLN LVLP LVSC LVSP MAAM MATT MESG MGEF MISC MOVT MRPH MSTT MTPT MUSC MUST NAVI NAVM NOCM NOTE NPC_ OMOD OSWP OTFT OVIS PACK PCBN PCCN PCMT PDCL PERK PERS PGRE PHZD PKIN PLYR PMFT PNDT PROJ PSDC PTST QUST RACE REFR REGN RELA REVB RFGP RSGD RSPJ SCCO SCEN SCOL SCRL SDLT SECH SFBK SFPC SFPT SFTR SMBN SMEN SMQN SOUN SPCH SPEL SPGD STAG STAT STBH STDT STMP STND SUNP TACT TDED TERM TMLM TODD TRAV TRNS TXST VOLI VTYP WATR WBAR WEAP WKMF WRLD WTHR WTHS WWED ZOOM"),
    ("fo76", "TES4 AACT ACHR ACTI ADDN AECH ALCH AMDL AMMO ANIO AORU ARMA ARMO ARTO ASPC ASTP AVIF BNDS BOOK BPTD CAMS CELL CLAS CLFM CLMT CMPO COBJ COLL CONT CPTH CSTY DEBR DFOB DIAL DLBR DLVW DMGT DOBJ DOOR DUAL ECZN EFSH ENCH EQUP EXPL EYES FACT FLOR FLST FSTP FSTS FURN GDRY GLOB GMST GRAS HAZD HDPT IDLE IDLM IMAD IMGS INFO INGR INNR IPCT IPDS KEYM KSSM KYWD LAND LAYR LCRT LCTN LENS LGTM LIGH LSCR LTEX LVLI LVLN LVSP MATO MATT MESG MGEF MISC MOVT MSTT MSWP MUSC MUST NAVI NAVM NOCM NOTE NPC_ OMOD OTFT OVIS PACK PARW PBAR PBEA PCON PERK PFLA PGRE PHZD PKIN PLYR PMIS PROJ QUST RACE REFR REGN RELA REVB RFCT RFGP SCCO SCEN SCOL SCSN SMBN SMEN SMQN SNCT SNDR SOPM SOUN SPEL SPGD STAG STAT TACT TERM TREE TRNS TXST VTYP WATR WEAP WRLD WTHR ZOOM AAMD AAPD ASTM ATXO AUVF AVTR CHAL CMPT CNCY CNDF COEN CPRD CSEN CURV DCGF DIST ECAT EMOT ENTM EQWG FISH GCVR GMRW LGDI LOUT LVLP LVPC MDSP MSCS PACH PCRD PEPF PLYT PMFT PPAK QMDL RESO SECH STHD STMP STND TEPF TRAP UTIL VOLI WAVE WSPR"),
    ("skyrimse", "TES4 AACT ACHR ACTI ADDN ALCH AMMO ANIO APPA ARMA ARMO ARTO ASPC ASTP AVIF BOOK BPTD CAMS CELL CLAS CLDC CLFM CLMT COBJ COLL CONT CPTH CSTY DEBR DIAL DLBR DLVW DOBJ DOOR DUAL ECZN EFSH ENCH EQUP EXPL EYES FACT FLOR FLST FSTP FSTS FURN GLOB GMST GRAS HAIR HAZD HDPT IDLE IDLM IMAD IMGS INFO INGR IPCT IPDS KEYM KYWD LAND LCRT LCTN LENS LGTM LIGH LSCR LTEX LVLI LVLN LVSP MATO MATT MESG MGEF MISC MOVT MSTT MUSC MUST NAVI NAVM NPC_ OTFT PACK PARW PBAR PBEA PCON PERK PFLA PGRE PHZD PLYR PMIS PROJ PWAT QUST RACE REFR REGN RELA REVB RFCT RGDL SCEN SCOL SCPT SCRL SHOU SLGM SMBN SMEN SMQN SNCT SNDR SOPM SOUN SPEL SPGD STAT TACT TREE TXST VOLI VTYP WATR WEAP WOOP WRLD WTHR"),
    ("oblivion", "TES4 ACHR ACRE ACTI ALCH AMMO ANIO APPA ARMO BOOK BSGN CELL CLAS CLMT CLOT CONT CREA CSTY DIAL DOOR EFSH ENCH EYES FACT FLOR FURN GLOB GMST GRAS HAIR IDLE INFO INGR KEYM LAND LIGH LSCR LTEX LVLC LVLI LVSP MGEF MISC NPC_ PACK PGRD PLYR QUST RACE REFR REGN ROAD SBSP SCPT SGST SKIL SLGM SOUN SPEL STAT TREE WATR WEAP WRLD WTHR"),
    ("fnv", "TES4 ACHR ACRE ACTI ADDN ALCH AMMO ANIO ARMA ARMO ASPC AVIF BOOK BPTD CAMS CELL CLAS CLMT COBJ CONT CPTH CREA CSTY DEBR DIAL DOBJ DOOR ECZN EFSH ENCH EXPL EYES FACT FLST FURN GLOB GMST GRAS HAIR HDPT IDLE IDLM IMAD IMGS INFO INGR IPCT IPDS KEYM LAND LGTM LIGH LSCR LTEX LVLC LVLI LVLN MESG MGEF MICN MISC MSTT MUSC NAVI NAVM NOTE NPC_ PACK PBEA PERK PGRE PLYR PMIS PROJ PWAT QUST RACE RADS REFR REGN RGDL SCOL SCPT SOUN SPEL STAT TACT TERM TREE TXST VTYP WATR WEAP WRLD WTHR ALOC AMEF CCRD CDCK CHAL CHIP CMNY CSNO DEHY HUNG IMOD LSCT MSET RCCT RCPE REPU SLPD"),
    ("fo3", "TES4 ACHR ACRE ACTI ADDN ALCH AMMO ANIO ARMA ARMO ASPC AVIF BOOK BPTD CAMS CELL CLAS CLMT COBJ CONT CPTH CREA CSTY DEBR DIAL DOBJ DOOR ECZN EFSH ENCH EXPL EYES FACT FLST FURN GLOB GMST GRAS HAIR HDPT IDLE IDLM IMAD IMGS INFO INGR IPCT IPDS KEYM LAND LGTM LIGH LSCR LTEX LVLC LVLI LVLN MESG MGEF MICN MISC MSTT MUSC NAVI NAVM NOTE NPC_ PACK PBEA PERK PGRE PLYR PMIS PROJ PWAT QUST RACE RADS REFR REGN RGDL SCOL SCPT SOUN SPEL STAT TACT TERM TREE TXST VTYP WATR WEAP WRLD WTHR"),
];
