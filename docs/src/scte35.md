# SCTE-35 decoding

While monitoring, streamtop decodes SCTE-35 cues from HLS tags (`#EXT-OATCLS-SCTE35`, `#EXT-X-SCTE35`, `#EXT-X-DATERANGE` with `SCTE35-OUT`, `SCTE35-IN`, `SCTE35-CMD`, and `#EXT-X-CUE-OUT` / `CUE-IN`) from DASH `emsg` boxes, and from binary payloads in MPD `<EventStream>` events (a `<Binary>` element, or the event body for a `...:bin` scheme). They appear in the event log and in the summary JSON.

Each binary `splice_info_section` seen while monitoring has its `CRC_32` checked. A wrong or missing CRC does not stop monitoring: the cue is still shown, and streamtop adds one `SCTE35_CRC` warning per cue to the event log and the findings (reason code `ERR_SCTE35_CRC_MISMATCH`).

## streamtop scte35

To decode a single cue without a stream, pass it to `streamtop scte35`:

```bash
streamtop scte35 "/DAvAAAAAAAA///wFAVIAACPf+/+c2nALv4AUsz1AAAAAAAKAAhDVUVJAAABNWLbowo="
```

```text
table_id            0xfc
protocol_version    0
splice_command      Splice Insert (0x05)
splice_event_id     1207959695 (0x4800008f)
out_of_network      yes
pts_time            1936310318 (21514.559089s)
break_duration      60.293567s
break_auto_return   yes
```

Accepted input:

* Base64 (standard or URL-safe alphabet)
* Hex, with or without `0x`. A string made only of hex digits is always read as hex
* An HLS tag line: `#EXT-OATCLS-SCTE35:...`, `#EXT-X-SCTE35:CUE="..."`, or `#EXT-X-DATERANGE` with `SCTE35-OUT`, `SCTE35-IN`, or `SCTE35-CMD`
* `-` to read the payload from stdin

```bash
streamtop scte35 0xFC302F000000000000FFFFF014054800008F7FEFFE7369C02EFE0052CCF500000000000A0008435545490000013562DBA30A
grep -m1 OATCLS playlist.m3u8 | streamtop scte35 -
streamtop scte35 --json "/DA0AAAAAAAA///wBQb+cr0AUAAeAhxDVUVJSAAAjn/PAAGlmbAICAAAAAAsoKGKNAIAmsnRfg=="
```

The text output covers `splice_insert`, `time_signal`, `splice_schedule`, `splice_null`, and `bandwidth_reservation`, and each segmentation descriptor (event id, type, duration, UPID, segment numbers, delivery flags). `--json` prints the same fields as the summary JSON. The command checks the section's `CRC_32` (CRC-32/MPEG-2) and exits 1 when the bytes are not a valid `splice_info_section`, when the CRC does not match, or when the input stops before the end that `section_length` declares. On a CRC problem the decode is still printed and the reason goes to stderr; `--ignore-crc` keeps the warning but exits 0.

It does not decrypt encrypted sections or encode new cues. For encoding and injection, see [threefive](https://github.com/superkabuki/threefive) or TSDuck.
