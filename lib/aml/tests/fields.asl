// Operation regions and fields over simulated I/O ports, memory, PCI
// configuration space and an embedded controller; index and bank fields;
// buffer fields over named buffers and over arguments (as _OSC does).
DefinitionBlock ("", "DSDT", 2, "ATRIUM", "FIELDS", 1)
{
    OperationRegion (PIO, SystemIO, 0x400, 0x10)
    Field (PIO, ByteAcc, NoLock, Preserve)
    {
        B0, 8,
        LO4, 4,
        HI4, 4,
        , 3,
        FLAG, 1,
        Offset (0x04),
        WRD, 16,
    }
    Field (PIO, DWordAcc, NoLock, WriteAsZeros)
    {
        Offset (0x08),
        DW, 32,
        Offset (0x0C),
        PART, 8,
    }

    OperationRegion (MEM, SystemMemory, 0xFED00000, 0x100)
    Field (MEM, AnyAcc, NoLock, Preserve)
    {
        Offset (0x10),
        Q64, 64,
        Offset (0x20),
        ODD, 12,
    }

    // An index/data pair, like a CMOS or SIO config port.
    OperationRegion (IDX, SystemIO, 0x70, 0x02)
    Field (IDX, ByteAcc, NoLock, Preserve) { INDX, 8, DATA, 8 }
    IndexField (INDX, DATA, ByteAcc, NoLock, Preserve)
    {
        Offset (0x0A),
        REGA, 8,
        Offset (0x32),
        CENT, 8,
    }

    // Bank selection through a register.
    OperationRegion (BNKR, SystemIO, 0x500, 0x04)
    Field (BNKR, ByteAcc, NoLock, Preserve) { BSEL, 8 }
    BankField (BNKR, BSEL, 0x02, ByteAcc, NoLock, Preserve)
    {
        Offset (0x01),
        BNK2, 8,
    }

    Scope (_SB)
    {
        Device (PCI0)
        {
            Name (_HID, EisaId ("PNP0A08"))
            Name (_BBN, Zero)
            Device (LPCB)
            {
                Name (_ADR, 0x001F0000)
                OperationRegion (LPC, PCI_Config, 0x00, 0x100)
                Field (LPC, AnyAcc, NoLock, Preserve)
                {
                    VID, 16,
                    DID, 16,
                }
            }
        }
    }

    Name (BUF0, Buffer (8) { 0, 0, 0, 0, 0, 0, 0, 0 })
    Method (BFW, 1)
    {
        CreateDWordField (BUF0, 0x02, MDW)
        Store (Arg0, MDW)
        Return (BUF0)
    }

    // The _OSC shape: fields over Arg3, returned to the caller.
    Method (OSC, 4)
    {
        CreateDWordField (Arg3, 0x00, CDW1)
        CreateDWordField (Arg3, 0x04, CDW2)
        And (CDW2, 0x1F, CDW2)
        Or (CDW1, 0x10, CDW1)
        Return (Arg3)
    }
}
