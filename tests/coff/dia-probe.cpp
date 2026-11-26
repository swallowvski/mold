// Read the CodeView one.c fixture using the installed x64 Visual Studio DIA SDK.
#include <windows.h>
#include <dia2.h>
#include <diacreate.h>
#include <wrl/client.h>
#include <cstdio>
#include <cstdlib>

using Microsoft::WRL::ComPtr;

static void check(HRESULT status, const char *query) {
  if (status != S_OK) {
    std::fprintf(stderr, "%s: HRESULT 0x%08lx\n", query, (unsigned long)status);
    std::exit(1);
  }
}

static bool check_address(IDiaSession *session, DWORD rva, enum SymTagEnum tag) {
  const char *query = tag == SymTagFunction ? "function" : "public";
  ComPtr<IDiaSymbol> symbol;
  HRESULT status = session->findSymbolByRVA(rva, tag, &symbol);
  std::printf("RVA %#lx %s lookup: %#lx\n", rva, query, (unsigned long)status);
  if (status != S_OK || !symbol) return false;
  BSTR name = nullptr;
  DWORD start;
  check(symbol->get_name(&name), "symbol name");
  check(symbol->get_relativeVirtualAddress(&start), "symbol RVA");
  std::printf("%s %ls at %#lx\n", query, name, start);
  bool answer = wcscmp(name, L"answer") == 0;
  SysFreeString(name);
  if (tag != SymTagFunction || !answer) return answer;

  ComPtr<IDiaEnumSymbols> locals;
  check(session->findChildrenExByRVA(symbol.Get(), SymTagData, L"x", nsCaseSensitive,
                                     rva, &locals), "local in RVA-selected function");
  LONG count;
  check(locals->get_Count(&count), "RVA local count");
  std::printf("RVA-selected function: %ld matches for x\n", count);
  if (count != 1) return false;
  ULONG fetched;
  ComPtr<IDiaSymbol> x, type;
  check(locals->Next(1, &x, &fetched), "RVA local");
  check(x->get_type(&type), "x type");
  DWORD base, location, reg;
  LONG offset;
  ULONGLONG size;
  check(type->get_baseType(&base), "x base type");
  check(type->get_length(&size), "x type size");
  check(x->get_locationType(&location), "x location");
  std::printf("x base type %lu, size %llu, location %lu\n", base, size, location);
  if (location != LocIsRegRel) return false;
  check(x->get_registerId(&reg), "x register");
  check(x->get_offset(&offset), "x offset");
  std::printf("x register %lu, offset %ld\n", reg, offset);
  return base == btInt && size == 4;
}

int wmain(int argc, wchar_t **argv) {
  if (argc != 3) return 2;
  ComPtr<IDiaDataSource> source;
  check(NoRegCoCreate(argv[1], __uuidof(DiaSource), IID_PPV_ARGS(&source)), "DIA SDK");
  check(source->loadDataFromPdb(argv[2]), "loadDataFromPdb");
  ComPtr<IDiaSession> session;
  check(source->openSession(&session), "openSession");
  ComPtr<IDiaSymbol> global;
  check(session->get_globalScope(&global), "global scope");
  ComPtr<IDiaEnumSymbols> matches;
  check(global->findChildren(SymTagFunction, L"answer", nsCaseSensitive, &matches), "global lookup");
  LONG count;
  check(matches->get_Count(&count), "global function count");
  std::printf("global answer matches: %ld\n", count);
  const bool global_found = count == 1;

  // Query the compiland independently so an absent global index cannot hide
  // the procedure's own data and source records.
  ComPtr<IDiaEnumSymbols> units;
  check(global->findChildren(SymTagCompiland, nullptr, nsNone, &units), "compilands");
  ComPtr<IDiaSymbol> unit;
  ULONG fetched;
  while (units->Next(1, unit.ReleaseAndGetAddressOf(), &fetched) == S_OK) {
    ComPtr<IDiaEnumSymbols> funcs;
    check(unit->findChildren(SymTagFunction, L"answer", nsCaseSensitive, &funcs), "functions");
    ComPtr<IDiaSymbol> func;
    if (funcs->Next(1, &func, &fetched) != S_OK) continue;
    DWORD rva;
    ULONGLONG size;
    check(func->get_relativeVirtualAddress(&rva), "function RVA");
    check(func->get_length(&size), "function length");
    std::printf("compiland answer RVA %#lx, size %llu\n", rva, size);
    ComPtr<IDiaEnumLineNumbers> lines;
    check(session->findLinesByRVA(rva, (DWORD)size, &lines), "source lines");
    ComPtr<IDiaLineNumber> line;
    DWORD return_rva = 0;
    while (lines->Next(1, line.ReleaseAndGetAddressOf(), &fetched) == S_OK) {
      DWORD number, address;
      check(line->get_lineNumber(&number), "line number");
      check(line->get_relativeVirtualAddress(&address), "line RVA");
      std::printf("line %lu at %#lx\n", number, address);
      if (number == 7) return_rva = address;
    }
    if (!return_rva) return 1;
    bool public_found = check_address(session.Get(), return_rva, SymTagPublicSymbol);
    bool function_found = check_address(session.Get(), return_rva, SymTagFunction);
    ComPtr<IDiaEnumSymbols> locals;
    // At the return statement x is live and has already been initialized.
    check(session->findChildrenExByRVA(func.Get(), SymTagData, L"x", nsCaseSensitive,
                                       return_rva, &locals), "local lookup at return");
    check(locals->get_Count(&count), "local count");
    std::printf("local x matches: %ld\n", count);
    if (count != 1) return 1;
    ComPtr<IDiaSymbol> local;
    check(locals->Next(1, &local, &fetched), "local x");
    DWORD kind;
    check(local->get_dataKind(&kind), "data kind");
    std::printf("x is local: %s\n", kind == DataIsLocal ? "yes" : "no");
    return global_found && kind == DataIsLocal && function_found && public_found ? 0 : 1;
  }
  std::fprintf(stderr, "no compiland function named answer\n");
  return 1;
}
