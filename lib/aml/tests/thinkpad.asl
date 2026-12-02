// The shape of a laptop's lid: an embedded controller with a field the
// firmware reads in _LID, a query method (_Qxx) the EC raises when the lid
// moves, and _REG gating EC access, as on ThinkPads and many others.
DefinitionBlock ("", "DSDT", 2, "ATRIUM", "LAPTOP", 1)
{
    Scope (_SB)
    {
        Device (PCI0)
        {
            Name (_HID, EisaId ("PNP0A08"))
            Device (LPC)
            {
                Name (_ADR, 0x001F0000)
                Device (EC)
                {
                    Name (_HID, EisaId ("PNP0C09"))
                    Name (_GPE, 0x16)
                    Name (ECON, Zero)
                    Method (_REG, 2)
                    {
                        If (LEqual (Arg0, 0x03)) { Store (Arg1, ECON) }
                    }
                    OperationRegion (ECOR, EmbeddedControl, 0x00, 0x100)
                    Field (ECOR, ByteAcc, NoLock, Preserve)
                    {
                        Offset (0x46),
                            , 2,
                        HPLD, 1,
                        Offset (0x50),
                        TMP0, 8,
                    }
                    Method (_Q2A, 0) { Notify (\_SB.LID, 0x80) }
                    Method (_Q2B, 0) { Notify (\_SB.LID, 0x80) }
                }
            }
        }
        Device (LID)
        {
            Name (_HID, EisaId ("PNP0C0D"))
            Method (_LID, 0)
            {
                If (\_SB.PCI0.LPC.EC.ECON) { Return (\_SB.PCI0.LPC.EC.HPLD) }
                Return (One)
            }
        }
    }
}
