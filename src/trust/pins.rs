// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Public verification parameters for the two GIP credential formats.
//! See README.md for provenance and how to check the pins.

pub(super) const RSA_EXPONENT: u32 = 65_537;

// (class, subclass, RSA modulus) in Xbox Accessories issuer order, 001–005.
pub(super) const RSA: [(u8, u8, &str); 5] = [
    (
        3,
        1,
        concat!(
            "905f9d320129c271819ac9b78d4350d90eeadd634299bf23a744e50f634a29c2",
            "eb1e196911ecfa904f52d68a9da99783cbe287d4252d544cfd200a461d1002c1",
            "3be3a09b742c555b3ac63de69fcb9f53ba4a1ddc40cc313d89257128fcd255ed",
            "08c467d8082a3f338359364dc51e134fcef400a6e231368894d906d9fb022af0",
            "a16768e791a4a230ac5ece5600a363b051f10b0dcaae048c06a1810e51ed98a0",
            "f207d4498b3dada44fa660de293ea63041de69fdc0a83b43cc9f985c9736660e",
            "5425384c8721572dd341a6ccd506f43a73e50cf28817a74e8e95f71e3b538b7a",
            "21bc5b9d4df09eb949670722da9229f7da4e4617b90ef646e0b39e96edf19625",
        ),
    ),
    (
        1,
        4,
        concat!(
            "b7d11f643bc42b90546c521328de71514b84601c2bb25a39103f7192b6c55403",
            "e8d5616db0d8d0dbd130c11794ed27f48df0068a4d6da58bc8b1a5c704d365fe",
            "d80fc75536d011fb375241ff7afc323fa71c0bc0dfc84d93aa3a7710e5ff8c71",
            "f104e85a67450452fca29b3ebfed46037930497677289fcda707e63404ea32fe",
            "6c04087fb2ede5a17969839ab8b393daa85e81dfc82e08d00e29439c1daf7709",
            "2d2c36bb5a77f987b34be555859d9a994bc1eb35faacdaaf95e569c20d8db625",
            "edbf78e8cd8044f08b523eeb25ee5af6dd25a93bad0a20819d50a1e582414c1e",
            "e3b619f89fbb5ae9a8d7539f5f8fb9adc53c6d5ee73145b6d2637ccedefcdf59",
        ),
    ),
    (
        1,
        2,
        concat!(
            "e78dab871eae2277104eb85fd21dc16fb52ffa153d0a9e860fa94627b6c742c9",
            "1ebb55246c6570836b07735881a47f007d87a2bc3590aa05d25e5213e0be8d4c",
            "251a43cf577cf9ffe15398623e5164b652054f4c3605f1f798cff26194c1c181",
            "729757851f16653cb8053fef6e29b24b9858ae696a77d82ecc81177b3cc6e591",
            "d532198b949ecb98f40edddf8fb44f5f8dafa5bac945d77eeee3bef4226db651",
            "06216a06c485c368e875fa9466af493756f32459db86cbb9692baa21c7d821c3",
            "1bca3f3e8bea211c88f8a550fae86deb40894d26de4b6957ed30cee6fb8cca83",
            "911918fde93e504f236890ed595f07036b263dea8373868aa40942bf7fb108c3",
        ),
    ),
    (
        3,
        3,
        concat!(
            "a9947c637d08282423ceca5974234175fd0cf1ea6ab8f9a66cf1b0cbd537fc5e",
            "8489a3d3a96698272cb025edcb64352ba58146445dd6693c153f2b4586c50858",
            "286a9603b84b6ec53c11d94a3afe6c6f08d1f84ee27247bd8c398ba9d57ce3ea",
            "e65d48655c1dbbab302769938c4fdddebb7dc229bf3704df9e4e512fcf20d0dd",
            "4beaf71a56068c40bd7d769ee90f563252348cbb2c26b85fdb45099c4510a7fd",
            "0bd9cf3f6d9e0a06658283de1736d242cd722d557cf3891d2cd61d9eb4a5b6d6",
            "a54e68d256428cc85548cc3ea125bc6e57a72ce1ff3f2b2fa5a8288efbc7cbd1",
            "9f8e40b96ec1dbb39e44834f17f015a6aef6eb2f7d33d636c9bd95a9ffa59257",
        ),
    ),
    (
        3,
        2,
        concat!(
            "a44128707c64d2850d6dee085c08c6117bdc0ca8f168d82b9245a2eee200cc96",
            "e2a20a0dfc4ebf5570094c51c3c6dfcec9b99d04b846f1f1a7796f8171f74903",
            "21af115006433f341093e6fa601778a0bd505bbb7f832f6d2f8b04f080672128",
            "61de2ddd80346b765461da0b69044f0031c0896e1f851907ea6a89e8c2c25ba1",
            "2bfb170ff53d54e6fbb9f53bb51c1bcc3c01b2793e1dc57c39784403ee64a79c",
            "b58b1cd31904f86801913ce58f4a48b87edafa80d37cbd65b9ac0140fa73c7bf",
            "bba8940682f7475b41551c2bd8e370bfc313521eb71852d6fbff23883a66c68d",
            "83be83c83156383f6b79a996420d5fec62e2a198774389d10c863ccc57c94095",
        ),
    ),
];

// IPCS issuer 1, P-256 affine coordinates X || Y in big-endian order.
pub(super) const IPCS: [u8; 64] = [
    0x2e, 0x60, 0xa9, 0x0c, 0x52, 0xa9, 0xd9, 0x60, 0xaa, 0x36, 0x65, 0xf2, 0x81, 0xf0, 0x79, 0xc2,
    0xb6, 0x31, 0x86, 0x26, 0x41, 0x50, 0x19, 0x6f, 0x5e, 0xf5, 0x50, 0x19, 0xd3, 0x4c, 0x23, 0x63,
    0x95, 0xe8, 0xe8, 0x26, 0xf2, 0x91, 0x0f, 0x71, 0x31, 0xae, 0x50, 0xd7, 0xbf, 0xb0, 0xb6, 0x34,
    0x90, 0x0c, 0xb8, 0xba, 0xb7, 0x7c, 0x18, 0x46, 0x9c, 0xd7, 0x08, 0x76, 0xda, 0x13, 0x5f, 0x25,
];
