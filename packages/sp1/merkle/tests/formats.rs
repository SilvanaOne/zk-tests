//! The bytes the 32-byte arms read and commit, pinned. The indexed map's code is shared with arms of
//! other digest widths, so a change there must not change what the existing guests see.

use merkle_bench::{
    arm::Arm,
    measure::{aligned, as_bytes},
    point::{Point, RunMode, Workload},
    prepare::witness_for,
};
use merkle_map::{
    imm::batch::TouchedLeaf,
    record::{HEADER_BYTES, Header, PublicValues},
};
use sha2::{Digest as _, Sha256};

/// The 11 arms that existed before arms of other widths were added.
const ARMS: [Arm; 11] = [
    Arm::ImmChainedSha2,
    Arm::ImmChainedSha256,
    Arm::ImmChainedPoseidon2,
    Arm::ImmBatchSha256,
    Arm::ImmBatchPoseidon2,
    Arm::JmtStockSha2,
    Arm::JmtStockSha256,
    Arm::JmtStockPoseidon2Sponge,
    Arm::JmtStockPoseidon2Node,
    Arm::JmtBatchSha256,
    Arm::JmtBatchPoseidon2,
];

/// The header field that sets the stop point.
const STOP_AFTER_OFFSET: usize = 20;

fn point(arm: Arm, workload: Workload) -> Point {
    Point {
        arm,
        workload,
        k: 12,
        sub_batches: 1,
        state: 60,
        height: if arm.is_jmt() { 0 } else { 10 },
        key_size: if workload == Workload::Append { 8 } else { 84 },
        value_size: 24,
        read_proofs: false,
        external_batch_hash: false,
        stop_after: 0,
        mode: RunMode::Execute,
        seed: 5,
    }
}

/// Every workload on every arm, each stop point, and each option an arm has.
fn points() -> Vec<Point> {
    let mut points = Vec::new();
    for arm in ARMS {
        for workload in [
            Workload::Insert,
            Workload::Update,
            Workload::Mixed,
            Workload::Append,
        ] {
            points.push(point(arm, workload));
        }
        for stop_after in [1, 2] {
            points.push(Point {
                stop_after,
                ..point(arm, Workload::Mixed)
            });
        }
    }
    for arm in [Arm::ImmBatchSha256, Arm::ImmBatchPoseidon2] {
        for workload in [Workload::Insert, Workload::Mixed] {
            points.push(Point {
                sub_batches: 3,
                ..point(arm, workload)
            });
        }
    }
    for arm in [
        Arm::ImmChainedPoseidon2,
        Arm::ImmBatchPoseidon2,
        Arm::JmtStockPoseidon2Node,
        Arm::JmtBatchPoseidon2,
    ] {
        points.push(Point {
            external_batch_hash: true,
            ..point(arm, Workload::Mixed)
        });
    }
    for arm in [
        Arm::JmtStockSha2,
        Arm::JmtStockSha256,
        Arm::JmtStockPoseidon2Node,
    ] {
        points.push(Point {
            read_proofs: true,
            ..point(arm, Workload::Mixed)
        });
    }
    points
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The run id, then the SHA-256 of the witness and of the public values. Captured before arms of
/// other widths were added. `PRINT_FORMATS=1 cargo test --release --test formats` prints the current
/// list.
const PINNED: &[(&str, &str, &str)] = &[
    (
        "imm_chained_sha2-insert-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "6f49f778d475fe7288b432454812b1bbdd78d99cd108351bd6c4f9fdaaf0aba3",
        "f8136978a23940abd4846c0422a916b326b4506118fb5507940e7a8731190298",
    ),
    (
        "imm_chained_sha2-update-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "7e1a094cceed6c0902fa17ee803d09a0bf3ed4328ccd768fcd32e987a723057d",
        "d00d17d210841ec45cb9916e201dcaf3b5b707ba502d6a1afaeaa11196e5d0dc",
    ),
    (
        "imm_chained_sha2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "2d70fe1740e27232d8e9604e59b4274aa68690b4cc0254e8019b5de355205ac7",
        "7eb4fff52828f06bf9e0d7b0830d59ce6103532f15fbb353e6ca09bf27a2c500",
    ),
    (
        "imm_chained_sha2-append-k12-b1-n60-h10-key8-val24-r0-x0-s5-stop0-execute",
        "24a1467a818b29bcbd4515eb8855eb1d1e462eb491531af38f716ff981e24e9f",
        "981d157bf48c15f20b2697e732d54a01b4a0736d11715b4a6336aa13d9fd11c8",
    ),
    (
        "imm_chained_sha2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop1-execute",
        "73b908b31dcbb35b41b208a107e8221e701735dc65f5966f7334fc1a6aa73980",
        "3e01f2ac34587287378591b6fe5d183873e18ccb47647f4163fd0f74b1ba5c1c",
    ),
    (
        "imm_chained_sha2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop2-execute",
        "e542ddb93b1b42880960acaa8ce3b82bfc59a922f553bd3631d77df58e543660",
        "04ffc93b4e447bc91873f7faf7986c057e9a310a158994f8e6bdda74345021c1",
    ),
    (
        "imm_chained_sha256-insert-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "6f49f778d475fe7288b432454812b1bbdd78d99cd108351bd6c4f9fdaaf0aba3",
        "9f644d0d55d3144d0f6e8425b7370733e5dccfa9ce29c3da6a80cbf49ef4689c",
    ),
    (
        "imm_chained_sha256-update-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "7e1a094cceed6c0902fa17ee803d09a0bf3ed4328ccd768fcd32e987a723057d",
        "0a7e86ab35f5b41634fd9b898fcc2c955387f9ef32248c07d2ddaaeea2b36e48",
    ),
    (
        "imm_chained_sha256-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "2d70fe1740e27232d8e9604e59b4274aa68690b4cc0254e8019b5de355205ac7",
        "344946c902671c7233bd6d77178b85a47d159f968f5c1ea9608e6984d9a192d9",
    ),
    (
        "imm_chained_sha256-append-k12-b1-n60-h10-key8-val24-r0-x0-s5-stop0-execute",
        "24a1467a818b29bcbd4515eb8855eb1d1e462eb491531af38f716ff981e24e9f",
        "72dda8c076548868faaebf4c6a5c804f494813bcf6d4cacfaf95797ca3b536df",
    ),
    (
        "imm_chained_sha256-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop1-execute",
        "73b908b31dcbb35b41b208a107e8221e701735dc65f5966f7334fc1a6aa73980",
        "4e835432a17f3ff8fdff8e7fd94db073b0d100802cdded444f8aa2caadd81c2f",
    ),
    (
        "imm_chained_sha256-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop2-execute",
        "e542ddb93b1b42880960acaa8ce3b82bfc59a922f553bd3631d77df58e543660",
        "cd85b72f2cc47496e5e969d33e95edb32d4df949eaf0164250abddac8047d136",
    ),
    (
        "imm_chained_poseidon2-insert-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "097bbecedf7ca709b533ba67406a8a938fed2591691afe55c5b16510b65e55d7",
        "0ed9ac9ab97cd551e90e1bdf10f21f5cbc6de5fc1a49dcce9a7814514548bba1",
    ),
    (
        "imm_chained_poseidon2-update-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "9fff81f200afab845e077d1996b555912661232163139f532e32784b35ac63a5",
        "2971c637d1b21fe93bcfd21e221bc268eaa2118288d98ce01696eafa7b8fdc31",
    ),
    (
        "imm_chained_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "7ed47577c2c8d040cbefc18ac5d4960d0dbce9777d01fa001634ad6ee6115ec6",
        "f5456b6a838fb888817968b52d5418820bb91f2f931db9ed5a3cc3689f88a24e",
    ),
    (
        "imm_chained_poseidon2-append-k12-b1-n60-h10-key8-val24-r0-x0-s5-stop0-execute",
        "e3e7f2ec5ef5975f87b25d3d9d2c59524812cb377f8756bb8389c6912b6d7451",
        "f90919f239df4f3197eb5fdf7900bfd72e4d9adb3d64e63a20879d275115bd8f",
    ),
    (
        "imm_chained_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop1-execute",
        "5bb1f9af5ac6c8db4529f7baae049a2ae248b538b10dca906641c961e8886fa1",
        "43a39169b8b9b0c77359433adc350d03daa4cb1c8e2ab3bf390e529abefd6cd7",
    ),
    (
        "imm_chained_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop2-execute",
        "dc017c632463e85e4d15d621d73e8d568f3f3d5c33e0bebea80c08ad0e9af0f0",
        "1dc402a9f32fb9ab549639fb9676a65166b91472c02d1c1af1154aee7a963b98",
    ),
    (
        "imm_batch_sha256-insert-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "5092a10b4b5e1f39fa8c739fb50c8497c5d628627a9d7b62ff183f8eeaa8acec",
        "9f644d0d55d3144d0f6e8425b7370733e5dccfa9ce29c3da6a80cbf49ef4689c",
    ),
    (
        "imm_batch_sha256-update-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "282d51db2554f4a16b5ae524d9a11a89820fb3d5a99e0e19cd769bfb7bba4fc9",
        "0a7e86ab35f5b41634fd9b898fcc2c955387f9ef32248c07d2ddaaeea2b36e48",
    ),
    (
        "imm_batch_sha256-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "1fcdb24c2127d6a845fe7b500c258b2a70a63a68de3fc37afddfcbd2fad58c96",
        "344946c902671c7233bd6d77178b85a47d159f968f5c1ea9608e6984d9a192d9",
    ),
    (
        "imm_batch_sha256-append-k12-b1-n60-h10-key8-val24-r0-x0-s5-stop0-execute",
        "963f11304a9e4defb37da358a97438287d2b9b861dd8cffa1c5727ac75caa05d",
        "72dda8c076548868faaebf4c6a5c804f494813bcf6d4cacfaf95797ca3b536df",
    ),
    (
        "imm_batch_sha256-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop1-execute",
        "d51f5beaa76b05b5e0e2fa12da0de0912b281c5e4d5e0635281c5ecf51578d2c",
        "4e835432a17f3ff8fdff8e7fd94db073b0d100802cdded444f8aa2caadd81c2f",
    ),
    (
        "imm_batch_sha256-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop2-execute",
        "7b0d5635a93ef73d3061daff6227f382280d0fb832259d44f422fd2a8dec4f28",
        "77963ad27aed4962103fa4b1ed0ce363afb1a36298c6781b3a36213e35e9d2c9",
    ),
    (
        "imm_batch_poseidon2-insert-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "0fb02817fc0b923b39023e1f3f983233a6624eaafcac3d27c2e954a9b274bf5d",
        "0ed9ac9ab97cd551e90e1bdf10f21f5cbc6de5fc1a49dcce9a7814514548bba1",
    ),
    (
        "imm_batch_poseidon2-update-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "fedd83a5d4f9655e1400347ee8455cdb594b7824ab3401f028cb9a99f50dee72",
        "2971c637d1b21fe93bcfd21e221bc268eaa2118288d98ce01696eafa7b8fdc31",
    ),
    (
        "imm_batch_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "9a7e54f7f63439a681bdfdc0f930a78d0ae275b6b9c7e60fef16acf26d785e11",
        "f5456b6a838fb888817968b52d5418820bb91f2f931db9ed5a3cc3689f88a24e",
    ),
    (
        "imm_batch_poseidon2-append-k12-b1-n60-h10-key8-val24-r0-x0-s5-stop0-execute",
        "1b6458cc317e0a91352575c89ed97c4a621402d1cd8735d8e49ae97a140109c9",
        "f90919f239df4f3197eb5fdf7900bfd72e4d9adb3d64e63a20879d275115bd8f",
    ),
    (
        "imm_batch_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop1-execute",
        "4431f9dbbee8a265da540d91eb43260ed0ff55f22cf888e66e5af6e0aa2fe794",
        "43a39169b8b9b0c77359433adc350d03daa4cb1c8e2ab3bf390e529abefd6cd7",
    ),
    (
        "imm_batch_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x0-s5-stop2-execute",
        "c891cdfe5912a1aa224e1c9ee25b844463980b32b6512876cd3a3d54a25ea055",
        "1725c9d9e1c0ca1d0b2443da667c34d7c15d692eee3f7986965fabda52b0d290",
    ),
    (
        "jmt_stock_sha2-insert-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "6e45d6464f089a9964e3b0afc26b2b14b4e7538640cbaf29e4f619866294813b",
        "f999b747a21ec566b1c9c43c5482337299401ffb9261420ad5a425d0f22a7d7f",
    ),
    (
        "jmt_stock_sha2-update-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "9d92199facb8643d6a64cb5796b3e68d4a6fa1b131ea79a7770ff992d23db0f7",
        "22a260ad7d527dd12e5d6dffbe6933ce404ca68dab50f296537044cb2549a04c",
    ),
    (
        "jmt_stock_sha2-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "33bc80f882b60fc84223d35517062521a9f3ffeec31957dbb212fef0b59718d8",
        "fdb32e0d808f0321191e625687f9e821048aba3d3f03e84d773736516ea03a8d",
    ),
    (
        "jmt_stock_sha2-append-k12-b1-n60-h0-key8-val24-r0-x0-s5-stop0-execute",
        "47895b962f5eb83dda049374912bdbc57b3288e2068bdb17981ac9084e23cfb1",
        "412b82912dc4b2a948ec0c98fbf27900cb297b7830d8f4feb78f318a334dc28c",
    ),
    (
        "jmt_stock_sha2-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop1-execute",
        "cf3f1b82b03202e4690c837292ea6781c7c2071d631ebaed2d9439c97059f7b1",
        "200ac01976e97846c748d31024a53be67c50b17d0b3a30d4cfab134b55ac5c02",
    ),
    (
        "jmt_stock_sha2-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop2-execute",
        "02938bf79685a02e8b50e91a6754ad97abcb9195ce617e5e1f849455a2b2d14a",
        "88a493b47aad21a73bfb1454484ddba3ac189bf95a0b773447e8ccee0c22b561",
    ),
    (
        "jmt_stock_sha256-insert-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "6e45d6464f089a9964e3b0afc26b2b14b4e7538640cbaf29e4f619866294813b",
        "885b3a1886641f4e19fcc19a005af978091a86b54fdf27c59598715514770bbf",
    ),
    (
        "jmt_stock_sha256-update-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "9d92199facb8643d6a64cb5796b3e68d4a6fa1b131ea79a7770ff992d23db0f7",
        "0e0b0df0acda743f36c9cd1277f7bd8f34ccdfaadfb5bf69e80df1b405aeab49",
    ),
    (
        "jmt_stock_sha256-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "33bc80f882b60fc84223d35517062521a9f3ffeec31957dbb212fef0b59718d8",
        "0cc93ab180374c01fe7f171a617d81787b530617d61508449d88198069291b3b",
    ),
    (
        "jmt_stock_sha256-append-k12-b1-n60-h0-key8-val24-r0-x0-s5-stop0-execute",
        "47895b962f5eb83dda049374912bdbc57b3288e2068bdb17981ac9084e23cfb1",
        "0d9dacccb277bcceab9eb1a0cd10475d31019d0c34d21af3fb037f42c9389cd8",
    ),
    (
        "jmt_stock_sha256-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop1-execute",
        "cf3f1b82b03202e4690c837292ea6781c7c2071d631ebaed2d9439c97059f7b1",
        "d0715f2af331a4c344ce166d9df4e34f2246777f9a73e84fe82bb38ad96e739e",
    ),
    (
        "jmt_stock_sha256-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop2-execute",
        "02938bf79685a02e8b50e91a6754ad97abcb9195ce617e5e1f849455a2b2d14a",
        "73431e8243ff4c52e4f45017be61e49722bbce7b32719ee575f3ae0a7664e646",
    ),
    (
        "jmt_stock_poseidon2_sponge-insert-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "2eec4fd98cbb0536969a5fad8e74447dc5f5c9bddf19ffc96a59f4923f0fce01",
        "ee2f25ccc792a3d64d3e23137594fc350862cf4bfefbceb68050dced27267cd8",
    ),
    (
        "jmt_stock_poseidon2_sponge-update-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "a735ebe2beae8f77c09b265f8d0f8055116456ca99db7582f3c512e0c4b2f6ce",
        "dd16c8ab6d72f997c3c9a4afea2bb89a5c861efc9f01241090871494e910a7fa",
    ),
    (
        "jmt_stock_poseidon2_sponge-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "d823a4a3ab821a251029c8298dad596b0e884223e7fa819a9999620fb133cfb5",
        "8d398c58259dca6a38af67fe4090abd550f4ea9a4b65a2a297b93765f21b0e2a",
    ),
    (
        "jmt_stock_poseidon2_sponge-append-k12-b1-n60-h0-key8-val24-r0-x0-s5-stop0-execute",
        "53331f24d0eda28b5b08393b6d03be527b01d696fcc5ba846cc4f16e8220ba91",
        "ca5068924fbd797bbb489b167b9c69663cd416ded9818c98c2ee59032acaf298",
    ),
    (
        "jmt_stock_poseidon2_sponge-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop1-execute",
        "2132e3a3cae3edb405da0d387414c95f7cbe098cc0b6795350d69d405b5d9224",
        "aba98590f4909a9fd961c80b6621fd0f7397013256d8d96a66c1a2a687935a19",
    ),
    (
        "jmt_stock_poseidon2_sponge-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop2-execute",
        "e8000562eb50f53fd22919862f986a707f560db12867cb8e38f6ccf934915984",
        "d4cd68563bc64e7025c4565d4328135745d2696e178d50fa085c5cdc15b744ff",
    ),
    (
        "jmt_stock_poseidon2_node-insert-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "f1985b7ddbc293baf352e3b029cffec9107187fdc54a972ebce5d0499bd6ee01",
        "f540c2a204d38fadd9c03ac934a2f0cb7637d96124b60dc2722c1c6647f10546",
    ),
    (
        "jmt_stock_poseidon2_node-update-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "52a78ff565a8cc0f6293724c078039a77711e37dbcdef91e876a7a347b932b0c",
        "0d815596fa5f408c01058e02ef1bb031af2e272cf7a0542b3676a436c2c2604a",
    ),
    (
        "jmt_stock_poseidon2_node-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "d097823d1ff49c4953c61b81c9dcc0eddaad75050b6870130ed2613871450971",
        "f6a0bf6994a14df9617bce060fea1152d4db752502151622de99c4cfb0f1e27f",
    ),
    (
        "jmt_stock_poseidon2_node-append-k12-b1-n60-h0-key8-val24-r0-x0-s5-stop0-execute",
        "ff75627b15fc8cdae27266b161e0e7ebe61d1a76ebb6be9e36c8d2d41bd30d4a",
        "fcd72d03ce1659f9aec6e2ab4ef86053686303cccdda58f42b73b330666880fc",
    ),
    (
        "jmt_stock_poseidon2_node-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop1-execute",
        "72a1292dd5b93109d6dd6306eda886afe7fa59bd69d13545f0c0722153f4f2b5",
        "77b159379ad5bddb06819043cfa47a729faebdebae8d711a78a02282d844124c",
    ),
    (
        "jmt_stock_poseidon2_node-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop2-execute",
        "65ed7ae9369c92368447705e92b1063c76263fd98e1af0ca0574a6dcfb7d9aad",
        "62167bc676edd2ec513d0ac3cdbfa8e8e51c0ef8fcba5b9fb35e9d5217243c1b",
    ),
    (
        "jmt_batch_sha256-insert-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "2c30f9fdb29b02c462e81fd452249e3980db6897f139cadc4a69ef69ca4cdf7f",
        "885b3a1886641f4e19fcc19a005af978091a86b54fdf27c59598715514770bbf",
    ),
    (
        "jmt_batch_sha256-update-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "8ce95b51107ccb1327220cb9294e0fa2f4d343d9f86de0025d40a824c57c659d",
        "0e0b0df0acda743f36c9cd1277f7bd8f34ccdfaadfb5bf69e80df1b405aeab49",
    ),
    (
        "jmt_batch_sha256-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "8da067c48a841e7d00ef7df5adb3a0fc3fc53d102c74e9f357c8af3602f0cdf5",
        "0cc93ab180374c01fe7f171a617d81787b530617d61508449d88198069291b3b",
    ),
    (
        "jmt_batch_sha256-append-k12-b1-n60-h0-key8-val24-r0-x0-s5-stop0-execute",
        "85fbaa68af896de186988abe9a8833946a6a43b0be3c2559781bd138d709d458",
        "0d9dacccb277bcceab9eb1a0cd10475d31019d0c34d21af3fb037f42c9389cd8",
    ),
    (
        "jmt_batch_sha256-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop1-execute",
        "06d5218fe0acd3abbf229ff812453fdb9c0ad029bff51b2a02cbe2a183d17949",
        "d0715f2af331a4c344ce166d9df4e34f2246777f9a73e84fe82bb38ad96e739e",
    ),
    (
        "jmt_batch_sha256-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop2-execute",
        "b2327866e4152a315146c6220a2ccbd093be575d9e781c51fd8e9075afad2a76",
        "73431e8243ff4c52e4f45017be61e49722bbce7b32719ee575f3ae0a7664e646",
    ),
    (
        "jmt_batch_poseidon2-insert-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "596daf47d13772c7d5364f9225d4ff31a58818c0341db30104becb66bfbeaa2d",
        "f540c2a204d38fadd9c03ac934a2f0cb7637d96124b60dc2722c1c6647f10546",
    ),
    (
        "jmt_batch_poseidon2-update-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "fff673b71b8164e07dfcc7263722c9cb46dfacc2e7136456c487ecaf3aa88577",
        "0d815596fa5f408c01058e02ef1bb031af2e272cf7a0542b3676a436c2c2604a",
    ),
    (
        "jmt_batch_poseidon2-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop0-execute",
        "da99316ca1cb8a388f6f0afdce1c7591245507c019439f745f1c3164acf74948",
        "f6a0bf6994a14df9617bce060fea1152d4db752502151622de99c4cfb0f1e27f",
    ),
    (
        "jmt_batch_poseidon2-append-k12-b1-n60-h0-key8-val24-r0-x0-s5-stop0-execute",
        "afd5ac99e1e92b76187799cd8b5f2e5902d6afc7abe31c836c8a318df1246967",
        "fcd72d03ce1659f9aec6e2ab4ef86053686303cccdda58f42b73b330666880fc",
    ),
    (
        "jmt_batch_poseidon2-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop1-execute",
        "9a97071277ea7625da34c0f0a2e8ebd26405bf7208feb28ca3fcdef23cf155d8",
        "77b159379ad5bddb06819043cfa47a729faebdebae8d711a78a02282d844124c",
    ),
    (
        "jmt_batch_poseidon2-mixed-k12-b1-n60-h0-key84-val24-r0-x0-s5-stop2-execute",
        "c0410ff196b10f8b38311c7200a917a76799b746a40fb48ac066d37a03b04430",
        "62167bc676edd2ec513d0ac3cdbfa8e8e51c0ef8fcba5b9fb35e9d5217243c1b",
    ),
    (
        "imm_batch_sha256-insert-k12-b3-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "00418233a0dcf2353a54f463eaab1e4f585c36986de1c759497437ce38c48551",
        "9f644d0d55d3144d0f6e8425b7370733e5dccfa9ce29c3da6a80cbf49ef4689c",
    ),
    (
        "imm_batch_sha256-mixed-k12-b3-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "646728d404be173485e9de376d035b8edd1a65f8c2fce2d0d8a33ae5eedf2b11",
        "344946c902671c7233bd6d77178b85a47d159f968f5c1ea9608e6984d9a192d9",
    ),
    (
        "imm_batch_poseidon2-insert-k12-b3-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "7e66220b42d94c198f3c2bd7a697d1d3f230879ef5aa131f6f1a6ed00cf41428",
        "0ed9ac9ab97cd551e90e1bdf10f21f5cbc6de5fc1a49dcce9a7814514548bba1",
    ),
    (
        "imm_batch_poseidon2-mixed-k12-b3-n60-h10-key84-val24-r0-x0-s5-stop0-execute",
        "9169f3efc7308b5faf5e74751b5b59d4e69ecd2643bf3596dc21aad79e9cb38c",
        "f5456b6a838fb888817968b52d5418820bb91f2f931db9ed5a3cc3689f88a24e",
    ),
    (
        "imm_chained_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x1-s5-stop0-execute",
        "688f227b493ebfba997440fa6920dd5cdeb230cab4ade5b3a7000ce2a7032acb",
        "dd022d17659b1142a3a385645cdbd5f4e4ee70c9e9d73bb21dadff4e60f6f7c6",
    ),
    (
        "imm_batch_poseidon2-mixed-k12-b1-n60-h10-key84-val24-r0-x1-s5-stop0-execute",
        "619b01124dc574a44bd5cb1fdffd52c87a0fa9821aa09e3a824a09cd937f763f",
        "dd022d17659b1142a3a385645cdbd5f4e4ee70c9e9d73bb21dadff4e60f6f7c6",
    ),
    (
        "jmt_stock_poseidon2_node-mixed-k12-b1-n60-h0-key84-val24-r0-x1-s5-stop0-execute",
        "1441aac6ba225ecb819890b209ee5530a6a4cd8f1b055867bfe1f6747a7beeeb",
        "57350c5e2d39af8d4ce053b53132d4c5b9ae772e123e38da943831266579c1ed",
    ),
    (
        "jmt_batch_poseidon2-mixed-k12-b1-n60-h0-key84-val24-r0-x1-s5-stop0-execute",
        "d52eeac043c9b573092d30fac4bf1b73593eb829c24700a5107bf15f45fe8dd5",
        "57350c5e2d39af8d4ce053b53132d4c5b9ae772e123e38da943831266579c1ed",
    ),
    (
        "jmt_stock_sha2-mixed-k12-b1-n60-h0-key84-val24-r1-x0-s5-stop0-execute",
        "5c7004e2c11b0e904e23bc88a0ce80ce2a1181a450bf3cf08676f4660fad1d32",
        "0f66315f3c507b4edcee64f85c1ccb7546de3e90564bc6488cc845cf8744ffb1",
    ),
    (
        "jmt_stock_sha256-mixed-k12-b1-n60-h0-key84-val24-r1-x0-s5-stop0-execute",
        "5c7004e2c11b0e904e23bc88a0ce80ce2a1181a450bf3cf08676f4660fad1d32",
        "2730acbf4b0759123da07efdc88cb8a8f3be5aec4779c0914410a759d8e91584",
    ),
    (
        "jmt_stock_poseidon2_node-mixed-k12-b1-n60-h0-key84-val24-r1-x0-s5-stop0-execute",
        "764a59b496c45736c94a5a060bb74598e7456d0f4f8b1023450aa1cf6a742be3",
        "c688b21c12263643ebbd9af996ee23e136e82b2023817ede6536b24998214938",
    ),
];

#[test]
fn layouts_of_the_32_byte_arms_are_unchanged() {
    assert_eq!(HEADER_BYTES, 160);
    assert_eq!(size_of::<Header>(), 160);
    assert_eq!(core::mem::offset_of!(Header, stop_after), STOP_AFTER_OFFSET);
    assert_eq!(core::mem::offset_of!(Header, old_root), 64);
    assert_eq!(core::mem::offset_of!(Header, new_root), 96);
    assert_eq!(core::mem::offset_of!(Header, old_internal), 128);
    assert_eq!(size_of::<PublicValues>(), 152);
    assert_eq!(core::mem::offset_of!(PublicValues, stop_after), 12);
    assert_eq!(core::mem::offset_of!(PublicValues, old_len), 32);
    assert_eq!(core::mem::offset_of!(PublicValues, old_root), 56);
    assert_eq!(core::mem::offset_of!(PublicValues, new_root), 88);
    assert_eq!(core::mem::offset_of!(PublicValues, batch_hash), 120);
    assert_eq!(size_of::<TouchedLeaf>(), 104);
    assert_eq!(core::mem::offset_of!(TouchedLeaf, leaf), 8);
}

#[test]
fn witnesses_and_public_values_of_the_32_byte_arms_are_unchanged() {
    let mut actual = Vec::new();
    for point in points() {
        let (mut witness, _) = witness_for(&point).unwrap();
        witness[STOP_AFTER_OFFSET..STOP_AFTER_OFFSET + 4]
            .copy_from_slice(&point.stop_after.to_le_bytes());
        let words = aligned(&witness);
        let output = point.arm.native(as_bytes(&words));
        actual.push((
            point.run_id(),
            sha256_hex(&witness),
            sha256_hex(output.as_bytes()),
        ));
    }
    if std::env::var_os("PRINT_FORMATS").is_some() {
        for (run_id, witness, public_values) in &actual {
            println!(
                "    (\n        \"{run_id}\",\n        \"{witness}\",\n        \"{public_values}\",\n    ),"
            );
        }
    }
    let pinned: Vec<(String, String, String)> = PINNED
        .iter()
        .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
        .collect();
    assert_eq!(actual.len(), 77);
    assert_eq!(actual, pinned);
}
