// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

#pragma once

#include <QtGlobal>

namespace ucc
{
  struct AsyncOpSlot
  {
    quint64 gen = 0;
    quint64 readGen = 0;
    quint64 epoch = 0;
    bool busy = false;

    quint64 begin()
    {
      busy = true;
      ++readGen;
      return ++gen;
    }

    quint64 begin( quint64 connEpoch )
    {
      epoch = connEpoch;
      return begin();
    }

    quint64 beginRead()
    {
      return ++readGen;
    }

    quint64 beginRead( quint64 connEpoch )
    {
      epoch = connEpoch;
      return ++readGen;
    }

    void invalidateReads()
    {
      ++readGen;
    }

    bool isCurrent( quint64 g ) const
    {
      return g == gen;
    }

    bool isCurrent( quint64 g, quint64 connEpoch ) const
    {
      return g == gen && connEpoch == epoch;
    }

    bool isCurrentRead( quint64 g ) const
    {
      return g != 0 && g == readGen;
    }

    bool isCurrentRead( quint64 g, quint64 connEpoch ) const
    {
      return g != 0 && g == readGen && connEpoch == epoch;
    }

    void finish( quint64 g )
    {
      if ( g == gen )
        busy = false;
    }

    void finish( quint64 g, quint64 connEpoch )
    {
      if ( g == gen && connEpoch == epoch )
        busy = false;
    }

    void reset()
    {
      busy = false;
      ++gen;
      ++readGen;
    }

    void reset( quint64 connEpoch )
    {
      epoch = connEpoch;
      reset();
    }
  };
} // namespace ucc
