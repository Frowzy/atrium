// A revision 1 table: integers are 32 bits wide.
DefinitionBlock ("", "DSDT", 1, "ATRIUM", "REV1", 1)
{
    Method (ALL1, 0) { Return (Ones) }
    Method (WRP1, 0) { Return (Add (0xFFFFFFFF, 2)) }
    Method (NOT1, 0) { Return (Not (Zero)) }
}
