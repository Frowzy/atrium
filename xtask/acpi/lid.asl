// A test lid for QEMU (which has none), added with -acpitable. Its _LID
// reads the RTC's register D through the CMOS index/data ports; bit 7
// (valid RAM) is always 1, so the lid reads "open" (or "closed", compiled
// with -D CLOSED). It exercises device
// discovery, an IndexField over real ports, and the lid report at boot.
DefinitionBlock ("", "SSDT", 2, "ATRIUM", "LIDTEST", 1)
{
    Scope (\_SB)
    {
        Device (LID0)
        {
            Name (_HID, EisaId ("PNP0C0D"))
            OperationRegion (CMS, SystemIO, 0x70, 0x02)
            Field (CMS, ByteAcc, NoLock, Preserve) { CIDX, 8, CDAT, 8 }
            IndexField (CIDX, CDAT, ByteAcc, NoLock, Preserve)
            {
                Offset (0x0D),
                    , 7,
                VRT, 1,
            }
#ifdef CLOSED
            Method (_LID, 0) { Return (XOr (VRT, One)) }
#else
            Method (_LID, 0) { Return (VRT) }
#endif
        }
    }
}
