// SPDX-License-Identifier: GPL-3.0-or-later

#pragma once

#include <QLatin1String>

namespace ucc
{
inline constexpr char kDbusService[] = "com.uniwill.uccd";
inline constexpr char kDbusPath[] = "/com/uniwill/uccd";
inline constexpr char kDbusInterface[] = "com.uniwill.uccd";

inline constexpr QLatin1String kDbusServiceLatin1( kDbusService );
inline constexpr QLatin1String kDbusPathLatin1( kDbusPath );
inline constexpr QLatin1String kDbusInterfaceLatin1( kDbusInterface );
} // namespace ucc
